# Stripe payment plugin for Spitzli Cloud

The standalone Rust service is licensed under [Apache-2.0](LICENSE).
The optional [Cloud operator patch](integration/README.md) follows the
console's AGPL-3.0-only license. Building requires Rust 1.98+ and protoc.

One operator connects one Stripe test account per installation. The plugin
supports direct test keys and Stripe Connect OAuth for Standard accounts,
subscription Checkout, Billing Portal sessions and a PostgreSQL webhook inbox.
Configuration and OAuth are available to named operator staff only. The
plugin has no customer UI, public billing API or tenant credential entry.

## Installation

1. Use [the payment manifest](manifests/stripe/plugin.yml) and copy
   [the configuration](manifests/stripe/config.example.yml) outside the repo.
   The original [minimal configuration](config.example.yml) still runs the
   webhook inbox alone. Use a single loopback process per installation.
2. Apply [0001](sql/0001_webhook_inbox.sql) on a fresh local PostgreSQL
   database, then [0002](sql/0002_billing.sql),
   [0003](sql/0003_catalog.sql) and [0004](sql/0004_configuration.sql).
   Apply only missing migrations. Grant SELECT and INSERT on
   stripe_inbox.configuration for the append-only settings history.
   Grant SELECT and INSERT on stripe_inbox.products for the catalog. Grant the runtime role CONNECT, USAGE on stripe_inbox,
   SELECT and INSERT on incoming_events, and SELECT, INSERT and UPDATE on
   connections, attempts and settings. Supply SPITZLI_STRIPE_INBOX_DSN
   privately. Keep each installation in a separate database.
3. Mount the dedicated webhook signing secret, test API key and a separate
   operator token as private regular files. Use 32 random bytes encoded as
   64 lowercase hex characters for the token. The operator reads its copy
   from an owner-only file. Never return a stored Stripe key to the operator browser.
4. Configure the approved products, test customers and HTTPS return URLs.
   Billing account IDs are strings. An empty customer map and empty offers
   list allow setup before a catalog exists. Monthly licensed prices must
   include tax. Only standard Stripe-hosted session domains are accepted.
5. For [Stripe Connect](https://docs.stripe.com/connect/oauth-reference),
   use the platform's test key, development client ID and the intended
   connected Standard account ID. Register the exact public operator origin,
   optional base path and /plugins/stripe/connect/oauth/callback. Configure
   the same URL in the plugin. Exclude callback query strings from logs.
   Configure a connected-account webhook with account metadata. A direct
   installation instead omits connect and uses its own test key and dedicated
   account webhook. Restricted keys need account, price and product read
   access, product and price write access for catalog creation, Checkout
   and Portal session write access, read access to Checkout Sessions,
   subscriptions and invoices for reconciliation, plus Connect OAuth
   write permission for OAuth. Confirm the account's capabilities in Stripe.
6. Run `cargo run --locked -- /private/stripe.yml`. Keep /billing/* and
   /oauth/callback private. Route only POST /webhooks/stripe from Stripe.
   Health and readiness probes are /healthz and /readyz. Readiness covers
   the inbox. It does not imply Stripe authorization or live readiness.
7. For Core source 5c16bbf3, the [operator changes](integration/operator.patch)
   add an optional top-level operator JSON setting. The companion checkout
   cloud-stripe-operator already contains these changes.

```json
{
  "stripePlugin": {
    "origin": "http://127.0.0.1:8790",
    "tokenFile": "/run/secrets/stripe/operator"
  }
}
```

Open **Plugins → Stripe sandbox** in the operator. Connect and complete
consent within ten minutes in the same browser. Restarting the process or
starting another flow invalidates the first attempt. Only the matching
sandbox account with read_write scope is accepted. OAuth access and refresh
tokens are discarded. Requests use the platform key and Stripe-Account.
The panel shows the last local grant. A remote revocation can make that
status stale. Verify the grant in Stripe after ambiguous errors or consent
to an unintended account. Disconnect revokes the Standard account's grant.

## Optional operator-managed sandbox

The `--setup-only` command starts on the loopback socket from
`STRIPE_SETUP_LISTEN` and uses `STRIPE_SETUP_OPERATOR_FILE` for staff access.
Without an explicit `SPITZLI_STRIPE_LIVE` file the command keeps its
credential-free setup behavior. With that variable set, the provider reads a
private JSON document at the absolute path on every request except the
liveness endpoint. Mount the directory read-only in the provider and update
the file by atomic rename from the trusted operator. Use a private memory
volume, regular files owned by the process user and mode 0600. The operator
is responsible for encrypted durable storage, serialization of writers,
revision checks, auditing and authenticated access to the settings form.

Use a separate local database initialized with the four migrations and grants
above. Supply its loopback DSN through `SPITZLI_STRIPE_INBOX_DSN`. Set
`SPITZLI_STRIPE_SERVICE_TOKEN_FILE` for the Billing channel alone. It must
contain a different random 64-character lowercase hex token. Omitting it
reserves this channel with a random internal token, so the operator does not
gain checkout, portal or reconciliation privileges.

Start with a disabled document:

```json
{"revision":0,"configured":false}
```

With a saved test profile, the trusted operator writes the following shape.
All values below are placeholders. Keep the actual file out of Git and logs.

```json
{
  "revision": 1,
  "configured": true,
  "account": "acct_SANDBOX",
  "api_key": "rk_test_REPLACE",
  "webhook_secret": "whsec_REPLACE",
  "portal_return_url": "https://console.example.eu/account",
  "connect": null
}
```

Only `sk_test_` and `rk_test_` keys are accepted. For Connect set `connect` to
an object with `client_id` and `redirect_uri`. The callback must be on the
same HTTPS origin as the return URL and end in
`/plugins/stripe/connect/oauth/callback`. The file cannot select a Stripe API
server or change the listener, channel credentials, database or environment.

An authenticated GET to `/billing/status` loads a new document and returns
`configured` and `bootstrap_revision`. Check the expected revision before
reporting success. This acknowledgement verifies the local installation and
database. The operator must verify key ownership and webhook delivery
against the intended Stripe sandbox separately. The
first valid profile seeds the policy with empty offers and customers, no
product catalog, and checkout and portal disabled. Configure approved catalog
and customer details through the existing private configuration API, then
enable only the intended actions. After initialization, the stored database
policy takes precedence over bootstrap URLs. The original account and
Direct/Connect mode are bound to that installation. Rotation preserves
existing policy and invalidates pending OAuth state.

Each change needs a higher integer revision. Missing, malformed or insecure
files, invalid credentials and failed initialization return 503 and prevent
dispatch through a prior snapshot. Publish the last known good document at
a higher revision to recover. To disable, publish the disabled shape with an
increased revision. Existing subscriptions and remote grants remain in
Stripe. In-flight requests can complete, but subsequent WS messages require
the current document. `/healthz` checks liveness in all modes. `/readyz`
checks inbox access only after activation. Keep all routes private except the
signed webhook route as described above.

After `cargo build --locked`, run `python3 tests/live_setup.py` with Docker
and Python websockets installed. It exercises both modes against disposable
PostgreSQL instances without contacting Stripe.

## Runtime configuration

On the first start with billing enabled, the non-secret YAML settings seed
revision 1. Each restart loads the latest PostgreSQL revision. Use the same
database for exactly one process and one installation. API keys, webhook
signing secrets, operator authentication, TLS and listener configuration
stay in private bootstrap files. Do not copy deployment secrets into a URL,
a customer ID, a credential alias or an API request.

- GET /billing/describe returns input schemas generated from Rust DTOs for
  building clients and forms. GET /billing/status includes credential aliases,
  their account IDs and direct or Connect mode.
- GET /billing/configuration returns a complete editable document. Edit its
  fields and PUT it back with the original revision. The result includes
  the new revision. HTTP 409 requires reloading current state. HTTP 422
  means the policy or credentials do not match. Requests are bounded at
  256 KiB including transport framing where applicable.
- Use the existing credential alias `default` or provision additional aliases
  through top-level `credential_sets` as shown in the example. Each alias
  binds a sandbox account and mode to an API key and a dedicated webhook
  signing secret. Secrets and file paths are absent from API responses.
  The selected profile takes effect together with all other settings.
  Provision the matching webhook and finish processing pending events
  before switching. Inactive profiles do not receive webhooks. Disconnect
  the old Connect grant before changing account or client ID.
- Edit `connect` (client ID and callback), `catalog` (return URLs, buyer
  kinds and invoice countries), `customers`, `offers`, `portal_return_url`
  and `portal_configuration` through this same document. Set connect to null
  for a direct alias. Keep existing offer revisions immutable. To change
  an existing offer, publish a new revision. An existing Stripe customer
  cannot be reassigned to another billing account, including after removal.
  Replacing the document cancels any in-flight OAuth browser state.
- Feature switches use their own account-specific revision and endpoint.
  They start disabled on a new account. Updating the policy does not enable
  either feature or place an order. Only operators may use this API.

## Payment capability and Billing ownership

The manifest declares payment contract 1.0.0. Stripe runs one payment
adapter per installation. The name of its existing gRPC service is retained
for compatibility. Stripe products and prices are provider mappings. Creating
one never publishes a Cloud tariff, subscribes a customer, issues an invoice
in the Cloud ledger or grants resources. In a Billing deployment the Billing
plugin publishes the commercial tariff and references this adapter's approved
offer ID and revision. Core decides which entitlements are effective.

For a Billing deployment, configure a distinct 64-character lowercase hex
token mounted only into both server processes. In Stripe YAML set the
top-level field `billing_service_token_file`. In Billing YAML select the
same secret as `providers.stripe.token_file`. Keep the operator token separate.
Check `billing_managed: true` in the Stripe operator status.

| Credential | Authorized operations in managed mode |
| --- | --- |
| Operator | Status, credential aliases, payment provider configuration, OAuth, payment-product mappings and feature switches |
| Billing service | Checkout with expected amount and currency, portal, reconciliation, cancellation and plan changes at period end |

The transport checks each operation, including individual WS and MCP calls.
The description and MCP tool list are role-filtered. The operator cannot
start a Checkout or cancel a subscription. The Billing service cannot
reconfigure Stripe or create a product. In standalone installations that
omit `billing_service_token_file`, the existing operator token retains its
original sandbox endpoints. Cancellation and plan changes always require managed mode.

## Catalog and payment modes

Under Plugins → Stripe sandbox, create a product with a monthly EUR price
including tax, a Stripe tax code and a sales model. The plugin sends the
product and default recurring price in one idempotent Stripe request. The
catalog lists products created through this installation. It does not import
the Dashboard inventory or reconcile external edits. Checkout verifies the
current price and product against the saved record. Use the returned product
ID as offer with revision 1. Reserve the prod_ prefix for this catalog.
Omit billing.catalog to disable dynamic offers and keep only YAML offers.

| Seller | Connection | Checkout UI |
| --- | --- | --- |
| Operator (direct) | Test key or Connect OAuth | Stripe-hosted or Elements |
| Stripe Managed Payments | Direct test key, eligible account and product | Stripe-hosted |

See [Managed Payments restrictions](https://docs.stripe.com/payments/managed-payments#unsupported-integrations).
Selecting the mode never grants eligibility. The plugin stores the selection
with the offer and applies it to the Checkout Session. For a static YAML
offer, set sale_mode to direct or managed_payments and ui_mode to hosted
(default) or elements. The catalog API names the same UI field checkout_ui.

For [Elements](https://docs.stripe.com/checkout/custom/quickstart), integrate
[the form](examples/elements.html) and [the mount function](examples/elements.mjs)
in your own authenticated storefront. Load Stripe.js from Stripe, pass the
matching test publishable key and, for Connect, the connected account ID.
The caller supplies a server-authorized session. The customer may receive
only their own session credentials. Keep the operator token out of the
browser. Elements uses success_url as return_url. Verify payment separately.
Hosted requests pin 2026-11-18.endive and Elements creation pins
2026-12-16.endive. Validate both versions with the target sandbox.

## Private service contract

Both switches start disabled. Staff can enable Checkout and Portal separately.
The settings revision prevents silent overwrites. Disabling either switch
does not cancel subscriptions or pause webhook delivery.

Use the Billing service credential in managed mode. Keep both credentials
out of tenant applications. Resolve customer authorization before calling this private API.
The server resolves billing accounts, offer revisions and return URLs from the current policy.
Use a fresh non-personal attempt key for each new action. Repeat identical
requests with the same key after a retryable failure.

```json
{"billing_account":"10001","offer":"hosting","revision":1,"buyer_kind":"consumer","invoice_country":"DE","attempt_key":"checkout_example_0001","expected_unit_amount":900,"expected_currency":"eur"}
```

POST this body to /billing/checkout. For /billing/portal send only
billing_account and a separate attempt_key. Treat the returned URL as a
secret. The database stores request parameters and the session ID. It omits
session URLs. Changed or expired attempts return 409. After 23 hours
reconcile the original request in Stripe before initiating a new one.

The Billing plugin passes expected_unit_amount and expected_currency with
each checkout. A mismatch returns HTTP 409 before contacting Stripe.
Reconcile an existing checkout even if the checkout feature was later
disabled. POST /billing/reconcile takes the original billing_account,
attempt_key and session_id. It reads the stored intent and retrieves the
[current Stripe session](https://docs.stripe.com/api/checkout/sessions/retrieve)
with its subscription and latest invoice expanded. A mismatched account,
customer, price or attempt cannot grant access. The response distinguishes
initial payment (`paid`) from a currently active subscription with a settled
latest invoice and matching billing country (`active`). Decisions about
entitlements remain with the host. This call does not run a background worker,
consume the webhook inbox or independently handle refunds and disputes.

### Cancel at period end

POST /billing/cancel with the original checkout identity and a separate
operation ID. Use the same ID and body after an uncertain delivery.

```json
{"billing_account":"10001","attempt_key":"checkout_example_0001","session_id":"cs_test_EXAMPLE","operation_id":"cancel_example_0001"}
```

The service derives the subscription ID from the bound Stripe Session,
checks the account, customer, price and subscription, reserves the command
and requests [period-end cancellation](https://docs.stripe.com/billing/subscriptions/cancel).
The API key needs subscription write access. A receipt with
`cancel_at_period_end=true` confirms scheduling. A later reconciliation
confirms termination. Previously billed access can continue until then.
Replaying the operation returns its original receipt. No new Checkout is
created.

### Change a direct monthly plan at renewal

Only the managed Billing credential can POST /billing/change_plan. Supply the
original checkout identity, a new operation ID and the target provider mapping.

```json
{"billing_account":"10001","attempt_key":"checkout_example_0001","session_id":"cs_test_EXAMPLE","operation_id":"plan_change_example_0001","offer":"hosting_pro","revision":1,"expected_unit_amount":1500,"expected_currency":"eur"}
```

The current subscription must be active and paid. The eligible case is a
single automatically collected, tax-inclusive licensed monthly item with
quantity one. Both mappings must be direct sales on the same Stripe account
and use the same currency. This implementation rejects Managed Payments,
unknown existing schedules, pending cancellation, discounts, metered prices,
multiple items and complex tax or transfer settings. The Stripe key needs
read and write access to Subscription Schedules.

The adapter records the intent, uses [from_subscription](https://docs.stripe.com/api/subscription_schedules/create)
to migrate the original subscription, inspects the schedule and confirms an
unchanged current phase followed by the new price at renewal. It sets
proration_behavior to none on the update and the upcoming phase. Release
after one target month keeps the subscription running on that price.
The regular renewal invoice remains due. A scheduled response does not
grant a new plan. Reconciliation checks the observed subscription item,
billing period and matching paid invoice line before confirming access.
The previous invoice cannot authorize the target plan. Reuse the operation
ID on ambiguous responses and inspect the schedule manually after a conflict
or expiry. Never create a second checkout to recover a schedule.

The sandbox tests simulate Stripe's clock and invoice shape. Confirm the
target account, API version and [supported schedule options](https://docs.stripe.com/billing/subscriptions/subscription-schedules)
in a real sandbox before release.

### Private transports

All four transports use the same credential roles and business rules.
They run directly on the plugin and are separate from the public Cloud SDK.
OAuth consent remains an interactive operator browser action.

| REST | [gRPC Billing](proto/stripe.proto) | WebSocket method | MCP tool |
| --- | --- | --- | --- |
| GET /billing/configuration | GetConfiguration | configuration_get | stripe_configuration_get |
| PUT /billing/configuration | ReplaceConfiguration | configuration_replace | stripe_configuration_replace |
| POST /billing/change_plan | ChangePlan | change_plan | stripe_change_plan |
| POST /billing/cancel | Cancel | cancel | stripe_cancel |
| POST /billing/reconcile | Reconcile | reconcile | stripe_reconcile |
| GET /billing/status | GetStatus | status | stripe_status |
| POST /billing/settings | UpdateSettings | settings | stripe_settings |
| GET /billing/products | ListProducts | products_list | stripe_products_list |
| POST /billing/products | CreateProduct | products_create | stripe_products_create |
| POST /billing/checkout | Checkout | checkout | stripe_checkout |
| POST /billing/portal | Portal | portal | stripe_portal |

Example product request

```json
{"name":"Cloud Hosting","unit_amount":900,"tax_code":"txcd_10701100","sale_mode":"direct","checkout_ui":"hosted","attempt_key":"product_example_0001"}
```

Use HTTP/2 with service spitzli.stripe.v1.Billing. Enable the optional tls
listener in the example for WSS. Connect to wss://127.0.0.1:8791/billing/ws
using a certificate valid for the target IP. Send a text frame such as
`{"id":"1","method":"status","params":{}}`. The reply carries the same id
and either result or error.status. Provide authorization during upgrade.
Streamable HTTP MCP uses /billing/mcp. For Checkout and Portal the tool
result contains an ID and confidential client metadata under
`_meta["spitzli.cloud/session"]`. Use a trusted client that keeps metadata
out of model context and logs. MCP and WSS reject browser Origin headers.

## Verification and release

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
python3 tests/webhook_inbox.py
python3 tests/wss.py  # OpenSSL and Python websockets 15+
node --test tests/elements.test.mjs
SPITZLI_CLOUD_SOURCE=../cloud-stripe-operator python3 tests/operator_billing.py
# Include the separate Billing service, built locally from its own repository
SPITZLI_BILLING_SOURCE=../cloud-plugin-billing SPITZLI_CLOUD_SOURCE=../cloud-stripe-operator python3 tests/operator_billing.py
```

The Python tests create disposable local PostgreSQL 18 containers. The
operator test also runs the ignored Rust roundtrip with a local Stripe
fixture. Setting SPITZLI_CLOUD_SOURCE adds a Bun test with the actual Cloud
operator, a fixture identity and the plugin process. No Stripe account is
required. See the [release gates](docs/operator-runbook.md) for missing
production controls. Live keys and live deliveries are rejected.

## Language and integration boundaries

English is the source and fallback for Stripe UI. The form example takes
an optional locale, for example `de-AT`. To extract, translate and compile,
run `python3 examples/locale/compile.py`, fill in the German translations
in [de.po](examples/locale/de.po), then rerun the script. It uses GNU
gettext and Python 3 to generate a browser module from the compiled MO.
The optional Cloud operator patch includes a separate gettext catalog.

The operator checks named staff access with Core before using a server-side
service token. The standalone service receives no staff subject, project
claims or user JWT. A private token grants installation-wide access within its role.
Do not distribute it to customer applications. The API controls the payment
policy and selects credential bindings. Adding a new secret mount or changing
listener, TLS or database settings requires restarting the service.

The Chromium integration test submits the settings form through the actual
operator and Rust service, then reads the result from PostgreSQL. Identity
is simulated and the HTTP redirect is followed by the test. The Stripe
roundtrip uses an HTTP fixture. SPITZLI_BILLING_SOURCE adds the real
debug Billing binary, a disposable billing schema and entitlement checks
for open, paid, cancelled and repriced subscriptions. Add
SPITZLI_CORE_E2E=1 to route the test through the locally built Cloud Core
operator gateway using a fixture identity and disposable Core database. It does not confirm real
Stripe consent, a sandbox charge, webhook delivery from Stripe or a real
operator identity.

### Installation before Stripe credentials exist

For a deployment awaiting credentials, start spitzli-stripe-provider with
the sole argument --setup-only. Set STRIPE_SETUP_LISTEN to a loopback
socket and STRIPE_SETUP_OPERATOR_FILE to the owner-only file containing
the operator token. With SPITZLI_STRIPE_LIVE unset, the process exposes a
health probe and an authenticated connection status only. It accepts no webhooks or payments and makes no
Stripe requests. Provision the sandbox database and approved credentials
before replacing that argument with the actual configuration file or enabling
the [operator-managed sandbox](#optional-operator-managed-sandbox).
