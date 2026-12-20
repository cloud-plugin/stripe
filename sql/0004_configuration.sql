BEGIN;
-- Each database belongs to exactly one standalone Stripe installation.
-- The service may append revisions but never edit or discard historical bindings.
CREATE TABLE stripe_inbox.configuration (
    revision integer PRIMARY KEY CHECK (revision > 0),
    value jsonb NOT NULL CHECK (jsonb_typeof(value)='object'),
    changed_at timestamptz NOT NULL DEFAULT now()
);
COMMIT;
