The operator patch modifies Spitzli Cloud Core 5c16bbf3. It includes
AGPL-3.0-only console source and changes for the operator Stripe page,
settings, OAuth callbacks and catalog. See [LICENSE](LICENSE).
Apply from a clean checkout of that revision using
`git apply /path/to/cloud-plugin-stripe/integration/operator.patch`.
The plugin service is a separate Rust executable under Apache-2.0.

This patch also includes the schema-based billing operator view. Running it
requires Core's separate private billing gateway, migration 0074, and the
Billing plugin. Applying this UI patch alone does not install any server,
authorize any provider or enable charges. The full companion source lives
in the cloud-stripe-operator checkout.
