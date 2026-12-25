CREATE TABLE accounts (
    id SERIAL PRIMARY KEY,
    external_id UUID NOT NULL UNIQUE,
    name TEXT NOT NULL,
    balance NUMERIC(14, 2) NOT NULL DEFAULT 0.00 CHECK (balance >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE ledger_entries (
    id SERIAL PRIMARY KEY,
    account_id INT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    delta NUMERIC(14, 2) NOT NULL,
    note TEXT NOT NULL
);

CREATE INDEX idx_ledger_entries_account ON ledger_entries (account_id);
