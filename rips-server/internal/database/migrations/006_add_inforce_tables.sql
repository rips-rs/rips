-- Inforce data model for projection input.
--
-- Supertype/subtype with a load grouping:
--   inforce_loads        — named snapshot (e.g. "Q4 2025 inforce extract")
--   inforce_policies     — registry; (load_id, policy_id) PK enforces uniqueness
--   inforce_ul / _va     — product-specific detail tables, FK to registry
--   inforce_fund_buckets — per-policy bucket rows (IUL segments, VUL sub-accounts, UL vintage NMR)
--
-- The registry allows NULL product_type so partial loads don't break, and
-- reserves 'External' to mark contracts whose projection values come from
-- another system. The engine emits a diagnostic and skips projection for
-- both cases; the contracts still count toward inforce totals.

CREATE TABLE IF NOT EXISTS inforce_loads (
    load_id        BIGSERIAL PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    valuation_date DATE NOT NULL,
    source_system  TEXT,
    description    TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS inforce_policies (
    load_id        BIGINT NOT NULL REFERENCES inforce_loads(load_id) ON DELETE CASCADE,
    policy_id      BIGINT NOT NULL,
    policy_number  TEXT,
    product_id     TEXT,
    product_type   TEXT,
    valuation_date DATE,
    gender         VARCHAR(10),
    risk_class     VARCHAR(20),
    issue_age      INT,
    issue_date     DATE,
    status         VARCHAR(20),
    face_amount    DECIMAL(18, 2),
    annual_premium DECIMAL(18, 2),
    premium_mode   INT,
    loan_balance   DECIMAL(18, 2),
    PRIMARY KEY (load_id, policy_id),
    CONSTRAINT inforce_policies_product_type_chk
        CHECK (product_type IS NULL
               OR product_type = ''
               OR product_type IN ('UL', 'VUL', 'IUL', 'VA', 'Term', 'WL', 'External'))
);

CREATE INDEX IF NOT EXISTS idx_inforce_policies_load
    ON inforce_policies(load_id);
CREATE INDEX IF NOT EXISTS idx_inforce_policies_product_type
    ON inforce_policies(product_type);

CREATE TABLE IF NOT EXISTS inforce_ul (
    load_id           BIGINT NOT NULL,
    policy_id         BIGINT NOT NULL,
    account_value     DECIMAL(18, 2),
    surrender_value   DECIMAL(18, 2),
    nlg_shadow        DECIMAL(18, 2),
    cg_balance        DECIMAL(18, 2),
    PRIMARY KEY (load_id, policy_id),
    FOREIGN KEY (load_id, policy_id)
        REFERENCES inforce_policies(load_id, policy_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS inforce_va (
    load_id          BIGINT NOT NULL,
    policy_id        BIGINT NOT NULL,
    contract_value   DECIMAL(18, 2),
    gmdb_base        DECIMAL(18, 2),
    gmwb_base        DECIMAL(18, 2),
    gmab_base        DECIMAL(18, 2),
    PRIMARY KEY (load_id, policy_id),
    FOREIGN KEY (load_id, policy_id)
        REFERENCES inforce_policies(load_id, policy_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS inforce_fund_buckets (
    load_id        BIGINT NOT NULL,
    policy_id      BIGINT NOT NULL,
    bucket_id      TEXT NOT NULL,
    bucket_type    TEXT,
    balance        DECIMAL(18, 2),
    declared_rate  DECIMAL(10, 8),
    expires_on     DATE,
    PRIMARY KEY (load_id, policy_id, bucket_id),
    FOREIGN KEY (load_id, policy_id)
        REFERENCES inforce_policies(load_id, policy_id) ON DELETE CASCADE
);
