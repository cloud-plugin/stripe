BEGIN;

CREATE SCHEMA stripe_inbox;
REVOKE ALL ON SCHEMA stripe_inbox FROM PUBLIC;

CREATE TABLE stripe_inbox.incoming_events (
    livemode boolean NOT NULL,
    account text NOT NULL,
    event_id text NOT NULL,
    kind text NOT NULL,
    resource_id text NOT NULL,
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (livemode, account, event_id),
    CHECK (account ~ '^acct_[A-Za-z0-9_]+$' AND length(account) <= 255),
    CHECK (event_id ~ '^evt_[A-Za-z0-9_]+$' AND length(event_id) <= 255),
    CHECK (length(resource_id) BETWEEN 1 AND 255),
    CHECK (length(kind) BETWEEN 1 AND 64)
);

COMMIT;
