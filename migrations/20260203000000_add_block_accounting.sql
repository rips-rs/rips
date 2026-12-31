-- blocks: named groupings of policies for aggregate accounting
CREATE TABLE blocks (
    id UUID PRIMARY KEY,
    block_code VARCHAR(50) NOT NULL UNIQUE,
    block_name VARCHAR(255) NOT NULL,
    description TEXT,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- plancode_block_mappings: priority-based rules, plancode='*' is default
CREATE TABLE plancode_block_mappings (
    id UUID PRIMARY KEY,
    block_id UUID NOT NULL REFERENCES blocks(id),
    plancode VARCHAR(50) NOT NULL,
    min_face_amount DECIMAL(18, 2),
    max_face_amount DECIMAL(18, 2),
    min_issue_year INTEGER,
    max_issue_year INTEGER,
    priority INTEGER NOT NULL DEFAULT 0,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- block_account_mappings: per-block overrides for transaction_type -> account_code
CREATE TABLE block_account_mappings (
    id UUID PRIMARY KEY,
    block_id UUID NOT NULL REFERENCES blocks(id),
    transaction_type VARCHAR(50) NOT NULL,
    account_code VARCHAR(20) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (block_id, transaction_type)
);

-- default_account_mappings: system-wide fallbacks
CREATE TABLE default_account_mappings (
    id UUID PRIMARY KEY,
    transaction_type VARCHAR(50) NOT NULL UNIQUE,
    account_code VARCHAR(20) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- block_sampling_config: per-block sampling strategy
CREATE TABLE block_sampling_config (
    id UUID PRIMARY KEY,
    block_id UUID NOT NULL REFERENCES blocks(id) UNIQUE,
    sampling_mode VARCHAR(20) NOT NULL DEFAULT 'rate',
    sample_rate DECIMAL(5, 4),
    sample_seed BIGINT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- block_sample_policies: explicit sample list (when mode = 'explicit')
CREATE TABLE block_sample_policies (
    id UUID PRIMARY KEY,
    block_id UUID NOT NULL REFERENCES blocks(id),
    policy_id UUID NOT NULL REFERENCES policies(id),
    UNIQUE (block_id, policy_id)
);

-- Alter policies: add plancode
ALTER TABLE policies ADD COLUMN plancode VARCHAR(50);
CREATE INDEX idx_policies_plancode ON policies(plancode);

-- Alter transactions: add block_id, make policy_id nullable
ALTER TABLE transactions ADD COLUMN block_id UUID REFERENCES blocks(id);
ALTER TABLE transactions ALTER COLUMN policy_id DROP NOT NULL;
CREATE INDEX idx_transactions_block_id ON transactions(block_id);
