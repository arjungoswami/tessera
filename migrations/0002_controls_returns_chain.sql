-- 0002: idempotency scopes, optimistic concurrency, dual control, inbound
-- returns, the chain transaction journal, and USDC deposit addresses.

-- ------------------------------------------------------------ idempotency

-- Keys are scoped: a client ID, or 'internal' for operations endpoints.
ALTER TABLE idempotency_keys DROP CONSTRAINT idempotency_keys_client_id_fkey;
ALTER TABLE idempotency_keys RENAME COLUMN client_id TO scope;

-- ---------------------------------------------- optimistic concurrency

-- Every transition bumps the version; clients see it as the ETag and can
-- make a change conditional on it with If-Match.
ALTER TABLE payments ADD COLUMN version BIGINT NOT NULL DEFAULT 1;

-- ---------------------------------------------------------- dual control

-- One row per reviewer decision. Large approvals need two different people.
CREATE TABLE approvals (
    id          BIGSERIAL PRIMARY KEY,
    subject_id  TEXT NOT NULL,              -- pay_... or inb_...
    action      TEXT NOT NULL CHECK (action IN ('approve','release','assign','return')),
    -- Which review of the subject this belongs to. A payment that comes back
    -- to review starts a new round; earlier approvals do not carry over.
    round       INT NOT NULL DEFAULT 0 CHECK (round >= 0),
    reviewer    TEXT NOT NULL,
    note        TEXT,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (subject_id, action, round, reviewer)
);
CREATE TRIGGER approvals_append_only BEFORE UPDATE OR DELETE ON approvals
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- ------------------------------------------------------------- accounts

ALTER TABLE accounts DROP CONSTRAINT accounts_kind_check;
ALTER TABLE accounts ADD CONSTRAINT accounts_kind_check CHECK (kind IN
    ('client_liability','fed_master','usdc_treasury','in_flight','suspense',
     'fees','conversion','equity','usdc_deposits'));
INSERT INTO accounts (id, kind) VALUES
    ('acct_usdc_deposits', 'usdc_deposits'),   -- USDC at client deposit addresses, not yet swept
    ('acct_fees',          'fees');            -- sub-cent deposit dust

-- -------------------------------------------------------- inbound returns

ALTER TABLE inbound_transfers DROP CONSTRAINT inbound_transfers_status_check;
ALTER TABLE inbound_transfers ADD CONSTRAINT inbound_transfers_status_check CHECK (status IN
    ('credited','suspense','held_for_review','released','returning','returned'));
ALTER TABLE inbound_transfers
    ADD COLUMN returning_from    TEXT CHECK (returning_from IN ('suspense','held_for_review')),
    ADD COLUMN return_message_id TEXT UNIQUE,
    ADD COLUMN return_reason     TEXT,
    ADD COLUMN return_ref        TEXT,
    ADD COLUMN return_seq        INT NOT NULL DEFAULT 0,      -- bumps when a refused return is retried
    ADD COLUMN next_attempt_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    ADD COLUMN attempts          INT NOT NULL DEFAULT 0;
CREATE INDEX inbound_returning ON inbound_transfers (next_attempt_at) WHERE status = 'returning';

-- ------------------------------------------------- chain transaction journal

-- Every signed payout transaction is recorded *before* it is broadcast, so
-- after a crash we know which nonce a payment used and can replace a stuck
-- transaction with the same nonce instead of guessing.
CREATE TABLE chain_txs (
    id                        BIGSERIAL UNIQUE,          -- insertion order
    tx_hash                   TEXT PRIMARY KEY,
    message_id                TEXT NOT NULL,
    wallet                    TEXT NOT NULL,
    nonce                     BIGINT NOT NULL CHECK (nonce >= 0),
    max_fee_per_gas           TEXT NOT NULL,   -- wei, decimal string (u128)
    max_priority_fee_per_gas  TEXT NOT NULL,
    created_at                TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON chain_txs (message_id, id);
CREATE INDEX ON chain_txs (wallet, nonce);
CREATE TRIGGER chain_txs_append_only BEFORE UPDATE OR DELETE ON chain_txs
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- ------------------------------------------------------- USDC deposits

-- Deposit addresses are provisioned by the custody system (which holds their
-- keys and sweeps them); the payment core only watches them.
CREATE TABLE deposit_addresses (
    address     TEXT PRIMARY KEY CHECK (address ~ '^0x[0-9a-f]{40}$'),
    client_id   TEXT UNIQUE REFERENCES clients(id),
    assigned_at TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- How far each chain scanner has processed. Advanced in the same
-- transaction as the credits it produced, so each block range is applied once.
CREATE TABLE chain_cursors (
    name        TEXT PRIMARY KEY,
    next_block  BIGINT NOT NULL CHECK (next_block >= 0)
);

-- ------------------------------------------- payouts returned after settlement

-- A settled wire can come back later (pacs.004 from the beneficiary's bank,
-- linked to our original message). The payment moves to 'returned' and the
-- money goes back to the client.
ALTER TABLE payments DROP CONSTRAINT payments_status_check;
ALTER TABLE payments ADD CONSTRAINT payments_status_check CHECK (status IN
    ('created','screening','manual_review','blocked','approved','canceled',
     'submitting','submitted','unknown','completed','rejected','returned'));
ALTER TABLE payments ADD COLUMN return_ref TEXT UNIQUE;   -- IMAD of the inbound return

-- ------------------------------------------------------------- account freeze

-- A frozen client can't send; inbound funds are held for review.
ALTER TABLE clients
    ADD COLUMN frozen        BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN frozen_reason TEXT;

-- ------------------------------------------------------------- counterparties

-- Beneficiaries saved once, screened at creation, then paid by ID. The
-- financial address is immutable; creating the same address again returns
-- the existing counterparty.
CREATE TABLE counterparties (
    id             TEXT PRIMARY KEY,                 -- cp_...
    client_id      TEXT NOT NULL REFERENCES clients(id),
    beneficiary    JSONB NOT NULL,
    address_key    TEXT NOT NULL,                    -- normalized rail address, for dedupe
    status         TEXT NOT NULL CHECK (status IN ('active','pending_review','rejected')),
    blocked        BOOLEAN NOT NULL DEFAULT false,
    screening_note TEXT,
    metadata       JSONB NOT NULL DEFAULT '{}',
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (client_id, address_key)
);
ALTER TABLE payments ADD COLUMN counterparty_id TEXT REFERENCES counterparties(id);

-- Who made each compliance decision on a counterparty, and when.
CREATE TABLE counterparty_actions (
    id               BIGSERIAL PRIMARY KEY,
    counterparty_id  TEXT NOT NULL REFERENCES counterparties(id),
    action           TEXT NOT NULL CHECK (action IN ('activate','reject','block','unblock')),
    reviewer         TEXT NOT NULL,
    at               TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TRIGGER counterparty_actions_append_only BEFORE UPDATE OR DELETE ON counterparty_actions
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- Every on-chain deposit we have applied, including sub-cent dust that creates
-- no inbound transfer. Lets the scanner re-read overlapping block ranges
-- safely: a deposit is applied at most once, whatever the cursor does.
CREATE TABLE chain_deposits_seen (
    key         TEXT PRIMARY KEY,                 -- tx_hash:ordinal
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Who is paid and how much never changes after a payment is created: every
-- transition derives its journals from these columns.
CREATE FUNCTION payments_identity_immutable() RETURNS trigger AS $$
BEGIN
    IF NEW.amount <> OLD.amount OR NEW.client_id <> OLD.client_id OR NEW.rail <> OLD.rail
       OR NEW.currency <> OLD.currency OR NEW.message_id <> OLD.message_id
       OR NEW.beneficiary <> OLD.beneficiary THEN
        RAISE EXCEPTION 'payment % identity fields are immutable', OLD.id;
    END IF;
    RETURN NEW;
END $$ LANGUAGE plpgsql;
CREATE TRIGGER payments_identity_immutable BEFORE UPDATE ON payments
    FOR EACH ROW EXECUTE FUNCTION payments_identity_immutable();

-- Freeze and unfreeze decisions, append-only.
CREATE TABLE account_actions (
    id          BIGSERIAL PRIMARY KEY,
    client_id   TEXT NOT NULL REFERENCES clients(id),
    action      TEXT NOT NULL CHECK (action IN ('freeze','unfreeze','rotate_key')),
    actor       TEXT NOT NULL,
    reason      TEXT,
    at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TRIGGER account_actions_append_only BEFORE UPDATE OR DELETE ON account_actions
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- The vault's lifetime payout counter when its USDC was first recorded in
-- this ledger. Reconciliation compares payouts made since then, so a ledger
-- started against a vault that already has history still reconciles (the
-- opening balance of a bank reconciliation).
CREATE TABLE vault_baselines (
    vault             TEXT PRIMARY KEY,
    total_paid_units  NUMERIC(78, 0) NOT NULL CHECK (total_paid_units >= 0),
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TRIGGER vault_baselines_append_only BEFORE UPDATE OR DELETE ON vault_baselines
    FOR EACH ROW EXECUTE FUNCTION forbid_mutation();
