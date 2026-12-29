BEGIN;
CREATE TABLE stripe_inbox.products (
    account text NOT NULL,
    product_id text NOT NULL,
    attempt_key text NOT NULL,
    details jsonb NOT NULL CHECK (jsonb_typeof(details)='object'),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account, product_id),
    UNIQUE (account, attempt_key)
);
CREATE INDEX products_by_account ON stripe_inbox.products (account,created_at DESC,product_id);
COMMIT;
