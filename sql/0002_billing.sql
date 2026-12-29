BEGIN;
-- Optional sandbox billing, one provider process per installation.
CREATE TABLE stripe_inbox.connections (
  account text NOT NULL,
  client_id text NOT NULL,
  connected boolean NOT NULL,
  changed_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (account, client_id)
);
CREATE TABLE stripe_inbox.attempts (
  account text NOT NULL,
  operation text NOT NULL,
  attempt_key text NOT NULL,
  request jsonb NOT NULL CHECK (jsonb_typeof(request)='object'),
  created_at timestamptz NOT NULL DEFAULT now(),
  session_id text,
  PRIMARY KEY (account, operation, attempt_key)
);
CREATE TABLE stripe_inbox.settings (
  account text PRIMARY KEY,
  revision integer NOT NULL DEFAULT 1 CHECK (revision > 0),
  checkout_enabled boolean NOT NULL DEFAULT false,
  portal_enabled boolean NOT NULL DEFAULT false,
  changed_at timestamptz NOT NULL DEFAULT now()
);
COMMIT;
