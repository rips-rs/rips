-- Migration: Add assumption tables for per-block mortality and projection configuration.
--
-- Three tables:
--   mortality_tables   — named tables with age/year bounds metadata
--   mortality_rates    — dense rate data (table_id, issue_age, policy_year, rate)
--   block_assumptions  — maps each block to a mortality table + discount_rate + max_years

-- ============================================================================
-- mortality_tables
-- ============================================================================

CREATE TABLE IF NOT EXISTS mortality_tables (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    table_name  VARCHAR(100) NOT NULL UNIQUE,
    description TEXT,
    min_age     INT NOT NULL,
    max_age     INT NOT NULL,
    max_year    INT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

COMMENT ON TABLE mortality_tables IS 'Named mortality tables with age/year bounds metadata.';

-- ============================================================================
-- mortality_rates
-- ============================================================================

CREATE TABLE IF NOT EXISTS mortality_rates (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    table_id    UUID NOT NULL REFERENCES mortality_tables(id) ON DELETE CASCADE,
    issue_age   INT NOT NULL,
    policy_year INT NOT NULL,
    rate        DOUBLE PRECISION NOT NULL,
    UNIQUE (table_id, issue_age, policy_year)
);

CREATE INDEX IF NOT EXISTS idx_mortality_rates_table_id
    ON mortality_rates (table_id, issue_age, policy_year);

COMMENT ON TABLE mortality_rates IS 'Dense mortality rate data keyed by (table, issue_age, policy_year).';

-- ============================================================================
-- block_assumptions
-- ============================================================================

CREATE TABLE IF NOT EXISTS block_assumptions (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    block_id        UUID NOT NULL REFERENCES blocks(id) ON DELETE CASCADE,
    mortality_table VARCHAR(100) NOT NULL REFERENCES mortality_tables(table_name),
    product_type    VARCHAR(20) NOT NULL DEFAULT 'fixed',
    discount_rate   DOUBLE PRECISION NOT NULL,
    max_years       INT,
    -- Flexible-product fields (nullable for fixed blocks)
    credited_rate   DOUBLE PRECISION,
    max_months      INT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (block_id)
);

COMMENT ON TABLE block_assumptions IS 'Per-block assumption configuration linking blocks to mortality tables.';
COMMENT ON COLUMN block_assumptions.product_type IS 'fixed or flexible — determines which engine runs the block.';
