-- Tessera schema.
--
-- The ledger (journals, ledger_entries) is append-only and is the source of
-- truth. `balances` is a cache of the entries, updated in the same
-- transaction and checked against them by the invariant job. `payments` holds
-- current state; `payment_events` is its append-only audit trail.

-- ---------------------------------------------------------------- accounts

CREATE TABLE accounts (
    id          TEXT PRIMARY KEY,              -- acct_...
    kind        TEXT NOT NULL CHECK (kind IN
                  ('client_liability','fed_master','usdc_treasury','in_flight',
                   'suspense','fees','conversion','equity')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO accounts (id, kind) VALUES
    ('acct_fed_master',          'fed_master'),
    ('acct_usdc_treasury',       'usdc_treasury'),
    ('acct_usdc_conversion',     'conversion'),
    ('acct_in_flight_fedwire',   'in_flight'),
    ('acct_in_flight_base_usdc', 'in_flight'),
    ('acct_suspense',            'suspense'),
    ('acct_equity',              'equity');

-- A client is an API consumer whose money we hold in a liability account.
-- The client's ID is its liability account's ID.
CREATE TABLE clients (
    id               TEXT PRIMARY KEY REFERENCES accounts(id),
    name             TEXT NOT NULL,
    account_number   TEXT NOT NULL UNIQUE,     -- what inbound wires are addressed to
    api_key_hash     TEXT NOT NULL UNIQUE,     -- sha256 of the secret key; the key itself is never stored
    webhook_url      TEXT,
    webhook_secret   TEXT NOT NULL,            -- HMAC key for webhook signatures
    review_threshold BIGINT NOT NULL DEFAULT 10000000 CHECK (review_threshold > 0),  -- cents; above this, manual review
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ------------------------------------------------------------------ ledger

CREATE TABLE journals (
    id          TEXT PRIMARY KEY,              -- jrnl_...
    payment_id  TEXT,
    description TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON journals (payment_id);

CREATE TABLE ledger_entries (
    id          BIGSERIAL PRIMARY KEY,
    journal_id  TEXT NOT NULL REFERENCES journals(id),
    account_id  TEXT NOT NULL REFERENCES accounts(id),
    bucket      TEXT NOT NULL CHECK (bucket IN ('available','held')),
    currency    TEXT NOT NULL CHECK (currency IN ('USD','USDC')),
    amount      BIGINT NOT NULL CHECK (amount <> 0),   -- signed minor units; + debit, - credit
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON ledger_entries (account_id, id);
CREATE INDEX ON ledger_entries (journal_id);

-- Append-only: UPDATE and DELETE on financial records raise an error.
CREATE FUNCTION forbid_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION '% is append-only', TG_TABLE_NAME;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER ledger_entries_append_only BEFORE UPDATE OR DELETE ON ledger_entries
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();
CREATE TRIGGER journals_append_only BEFORE UPDATE OR DELETE ON journals
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();
-- TRUNCATE bypasses row triggers, so forbid it separately.
CREATE TRIGGER ledger_entries_no_truncate BEFORE TRUNCATE ON ledger_entries
    FOR EACH STATEMENT EXECUTE FUNCTION forbid_mutation();
CREATE TRIGGER journals_no_truncate BEFORE TRUNCATE ON journals
    FOR EACH STATEMENT EXECUTE FUNCTION forbid_mutation();

-- Every journal nets to zero per currency, checked at commit. This is a
-- second line of defence: the Rust JournalBuilder already refuses to build
-- an unbalanced journal.
CREATE FUNCTION check_journal_balanced() RETURNS trigger AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM ledger_entries
        WHERE journal_id = NEW.journal_id
        GROUP BY currency HAVING SUM(amount) <> 0
    ) THEN
        RAISE EXCEPTION 'journal % does not balance', NEW.journal_id;
    END IF;
    RETURN NULL;
END $$ LANGUAGE plpgsql;
CREATE CONSTRAINT TRIGGER journal_balanced AFTER INSERT ON ledger_entries
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_journal_balanced();

-- Cached balances, updated in the same transaction as the entries.
-- Funds checks lock the row with SELECT ... FOR UPDATE.
CREATE TABLE balances (
    account_id  TEXT NOT NULL REFERENCES accounts(id),
    bucket      TEXT NOT NULL CHECK (bucket IN ('available','held')),
    currency    TEXT NOT NULL CHECK (currency IN ('USD','USDC')),
    amount      BIGINT NOT NULL DEFAULT 0,
    version     BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, bucket, currency)
);

-- ---------------------------------------------------------------- payments

CREATE TABLE payments (
    id               TEXT PRIMARY KEY,         -- pay_...
    client_id        TEXT NOT NULL REFERENCES clients(id),
    rail             TEXT NOT NULL CHECK (rail IN ('fedwire','base_usdc')),
    amount           BIGINT NOT NULL CHECK (amount > 0),
    currency         TEXT NOT NULL CHECK (currency = 'USD'),
    beneficiary      JSONB NOT NULL,
    description      TEXT,
    metadata         JSONB NOT NULL DEFAULT '{}',
    status           TEXT NOT NULL CHECK (status IN
                       ('created','screening','manual_review','blocked','approved','canceled',
                        'submitting','submitted','unknown','completed','rejected')),
    message_id       TEXT NOT NULL UNIQUE,     -- deterministic, sent to the rail
    rail_ref         TEXT,                     -- IMAD / transaction hash
    failure_code     TEXT,
    failure_message  TEXT,
    value_date       DATE,                     -- Fedwire business day the wire settles on
    next_attempt_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts         INT NOT NULL DEFAULT 0,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON payments (client_id, id);
-- Worker queues: only non-terminal payments are ever scanned.
CREATE INDEX payments_work ON payments (status, next_attempt_at)
    WHERE status IN ('created','screening','approved','submitting','unknown','submitted');

CREATE TABLE payment_events (
    id           BIGSERIAL PRIMARY KEY,
    payment_id   TEXT NOT NULL REFERENCES payments(id),
    from_status  TEXT,
    to_status    TEXT NOT NULL,
    actor        TEXT NOT NULL,                -- api, worker name, or a human reviewer
    note         TEXT,
    at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON payment_events (payment_id, id);
CREATE TRIGGER payment_events_append_only BEFORE UPDATE OR DELETE ON payment_events
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- ------------------------------------------------------------- idempotency

-- One row per (client, key). Written in the same transaction as the work it
-- protects, so a concurrent duplicate blocks on the primary key and then
-- reads the committed response.
CREATE TABLE idempotency_keys (
    client_id        TEXT NOT NULL REFERENCES clients(id),
    key              TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 255),
    request_method   TEXT NOT NULL,
    request_path     TEXT NOT NULL,
    request_hash     TEXT NOT NULL,            -- sha256 of the canonical JSON body
    response_status  INT,
    response_body    JSONB,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (client_id, key)
);
CREATE INDEX ON idempotency_keys (created_at);

-- ---------------------------------------------------------- outbox / events

-- Transactional outbox. Each row is an event (exposed as evt_<id>), written
-- in the same transaction as the state change it describes. The webhook
-- worker claims rows with FOR UPDATE SKIP LOCKED and delivers at least once.
CREATE TABLE outbox (
    id               BIGSERIAL PRIMARY KEY,
    client_id        TEXT REFERENCES clients(id),
    topic            TEXT NOT NULL,            -- e.g. payment.completed
    payload          JSONB NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at     TIMESTAMPTZ,
    attempts         INT NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_error       TEXT
);
CREATE INDEX outbox_pending ON outbox (next_attempt_at) WHERE delivered_at IS NULL;
CREATE INDEX ON outbox (client_id, id);

-- ----------------------------------------------------------------- inbound

CREATE TABLE inbound_transfers (
    id                TEXT PRIMARY KEY,        -- inb_...
    rail              TEXT NOT NULL CHECK (rail IN ('fedwire','base_usdc')),
    rail_message_id   TEXT NOT NULL UNIQUE,    -- IMAD or tx_hash:log_index; dedupes redelivery
    amount            BIGINT NOT NULL CHECK (amount > 0),
    currency          TEXT NOT NULL CHECK (currency = 'USD'),
    client_id         TEXT REFERENCES clients(id),
    status            TEXT NOT NULL CHECK (status IN
                        ('credited','suspense','held_for_review','released','returned')),
    originator_name   TEXT,
    beneficiary_ref   TEXT NOT NULL,           -- account number or deposit address as received
    screening_note    TEXT,
    raw               JSONB NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON inbound_transfers (status);
