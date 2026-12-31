-- Dedicated 8-digit AA-BB-CC-DD derivative hedging accounts (`spec/va-dynamic-hedging`
-- D4, #450): separates realized hedge P&L (00413520) and derivative transaction/roll
-- costs (00513520) from general realized capital gains (00413500) and G&A overhead
-- (00518500).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00413520', 'Realized Derivative Gains (Losses) - Hedging', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00513520', 'Derivative Transaction and Roll Costs',        'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
