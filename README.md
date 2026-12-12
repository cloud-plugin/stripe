# Spitzli Cloud Stripe adapter

This repository contains the first test-mode Stripe adapter for Spitzli Cloud.
It prepares subscription Checkout parameters from an approved offer revision
and durably records selected Stripe v1 snapshot events in PostgreSQL.
The binary exposes a loopback webhook listener and readiness endpoint.

Core owns Billing IAM, billing accounts, offer revisions, and entitlements.
The adapter currently builds independently of Core. Core's distribution
continues to work without billing. Real Checkout creation and customer
binding belong to the future Billing contract and worker. The listener and
Checkout preparation reject live mode.

## Local verification

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
python3 tests/webhook_inbox.py
```

The HTTP test uses Docker and the PostgreSQL 18 Alpine image. It tests a
least-privilege inbox role, tampered and expired signatures, account and
environment binding, concurrent retries, conflicting event IDs, an
unavailable write path, and replay after service restart. It talks only to
local fixture services.

See the [operator runbook](docs/operator-runbook.md) for Stripe sandbox
setup, the first paid test, Norman, and release gates.
