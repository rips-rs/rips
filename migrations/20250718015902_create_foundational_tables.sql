-- Foundational tables for the RIPS system

-- Table to store metadata about each projection run
CREATE TABLE projection_runs (
    id UUID PRIMARY KEY,
    run_started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    run_completed_at TIMESTAMPTZ,
    status VARCHAR(20) NOT NULL,
    projection_parameters JSONB
);

-- Base table for all policies, holding common data
CREATE TABLE policies (
    id UUID PRIMARY KEY,
    policy_number VARCHAR(50) NOT NULL UNIQUE,
    product_type VARCHAR(20) NOT NULL,
    issue_date DATE NOT NULL,
    status VARCHAR(20) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Header for every financial event (transaction)
CREATE TABLE transactions (
    id UUID PRIMARY KEY,
    projection_run_id UUID REFERENCES projection_runs(id),
    policy_id UUID NOT NULL REFERENCES policies(id),
    projection_date DATE NOT NULL,
    transaction_date TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    source VARCHAR(100) NOT NULL,
    description TEXT
);

-- Individual debit and credit lines for each transaction
CREATE TABLE journal_entries (
    id BIGSERIAL PRIMARY KEY,
    transaction_id UUID NOT NULL REFERENCES transactions(id),
    account_id UUID NOT NULL REFERENCES chart_of_accounts(id),
    debit DECIMAL(18, 4) NOT NULL,
    credit DECIMAL(18, 4) NOT NULL,
    description TEXT,
    CONSTRAINT debit_or_credit_required CHECK (debit >= 0 AND credit >= 0 AND (debit > 0 OR credit > 0)),
    CONSTRAINT debit_and_credit_exclusive CHECK (debit = 0 OR credit = 0)
);

-- Add indexes for performance
CREATE INDEX idx_policies_product_type ON policies(product_type);
CREATE INDEX idx_policies_status ON policies(status);
CREATE INDEX idx_transactions_policy_id ON transactions(policy_id);
CREATE INDEX idx_transactions_projection_date ON transactions(projection_date);
CREATE INDEX idx_journal_entries_transaction_id ON journal_entries(transaction_id);
CREATE INDEX idx_journal_entries_account_id ON journal_entries(account_id);