-- Migration: Seed demo blocks, plancode mappings, account mappings, block assumptions, and policies.
--
-- All inserts use ON CONFLICT DO NOTHING so the migration is idempotent.

-- ============================================================================
-- Blocks
-- ============================================================================

INSERT INTO blocks (id, block_code, block_name, description)
VALUES
    ('a0000000-0000-0000-0000-000000000001', 'TERM', 'Term Life Block', 'Block for all term life products'),
    ('a0000000-0000-0000-0000-000000000002', 'WL',   'Whole Life Block', 'Block for all whole life products')
ON CONFLICT (block_code) DO NOTHING;

-- ============================================================================
-- Plancode → Block mappings
-- ============================================================================

INSERT INTO plancode_block_mappings (id, block_id, plancode, priority)
VALUES
    ('b0000000-0000-0000-0000-000000000001', 'a0000000-0000-0000-0000-000000000001', 'T100', 10),
    ('b0000000-0000-0000-0000-000000000002', 'a0000000-0000-0000-0000-000000000001', 'T200', 10),
    ('b0000000-0000-0000-0000-000000000003', 'a0000000-0000-0000-0000-000000000002', 'WL100', 10)
ON CONFLICT DO NOTHING;

-- ============================================================================
-- Default account mappings (system-wide fallbacks)
-- ============================================================================

INSERT INTO default_account_mappings (id, transaction_type, account_code)
VALUES
    ('c0000000-0000-0000-0000-000000000001', 'premium',        'R4010'),
    ('c0000000-0000-0000-0000-000000000002', 'death_claim',    'X5010'),
    ('c0000000-0000-0000-0000-000000000003', 'surrender',      'X5020'),
    ('c0000000-0000-0000-0000-000000000004', 'reserve_change', 'L2010'),
    ('c0000000-0000-0000-0000-000000000005', 'cash',           'A1010')
ON CONFLICT (transaction_type) DO NOTHING;

-- ============================================================================
-- Block assumptions (link blocks to GOMPERTZ_DEMO mortality table)
-- ============================================================================

INSERT INTO block_assumptions (id, block_id, mortality_table, product_type, discount_rate, max_years)
VALUES
    ('d0000000-0000-0000-0000-000000000001', 'a0000000-0000-0000-0000-000000000001', 'GOMPERTZ_DEMO', 'fixed', 0.05, 20),
    ('d0000000-0000-0000-0000-000000000002', 'a0000000-0000-0000-0000-000000000002', 'GOMPERTZ_DEMO', 'fixed', 0.04, 30)
ON CONFLICT (block_id) DO NOTHING;

-- ============================================================================
-- Demo policies (3 Term, 2 Whole Life) with actuarial fields populated
-- ============================================================================

INSERT INTO policies (id, policy_number, product_type, issue_date, status, plancode, issue_age, face_amount, annual_premium, gender, risk_class)
VALUES
    ('e0000000-0000-0000-0000-000000000001', 'POL-T100-001', 'TermLife',  '2020-01-01', 'active', 'T100', 35, 500000.00, 850.00, 'Male',   'Standard'),
    ('e0000000-0000-0000-0000-000000000002', 'POL-T100-002', 'TermLife',  '2021-06-15', 'active', 'T100', 42, 250000.00, 1200.00, 'Female', 'Preferred'),
    ('e0000000-0000-0000-0000-000000000003', 'POL-T200-001', 'TermLife',  '2019-03-01', 'active', 'T200', 28, 1000000.00, 1500.00, 'Male',   'Standard'),
    ('e0000000-0000-0000-0000-000000000004', 'POL-WL100-001', 'WholeLife', '2018-09-01', 'active', 'WL100', 45, 300000.00, 4500.00, 'Male',   'Standard'),
    ('e0000000-0000-0000-0000-000000000005', 'POL-WL100-002', 'WholeLife', '2022-01-01', 'active', 'WL100', 30, 200000.00, 2200.00, 'Female', 'Preferred')
ON CONFLICT (policy_number) DO NOTHING;
