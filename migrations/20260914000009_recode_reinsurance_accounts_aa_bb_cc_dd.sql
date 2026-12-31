-- The reinsurance bridge recoded to AA-BB-CC-DD. `CC = 90` is the family.
--
-- Apply with:  psql ... -f <this>
--
--   X5310  -> 00519000  Reinsurance Premiums Ceded
--   R4330  -> 00419020  Reinsurance Recoveries - Death
--             00419030                        - Surrender
--             00419032                        - Maturity
--   R4310  -> 00419042  Ceding Commission Income
--   L2015  -> 00219000  Reserve Credit for Reinsurance Ceded
--   A1210  -> 00112090  Reinsurance Recoverables
--
-- AA = 00, NOT 90. The taxonomy note offers both — overlay the product code
-- with CC = 90, or move the whole ceded book to AA = 90. This chart takes
-- neither literally: `build_reinsurance_mappings` builds ONE mapping set from
-- the chart with no product argument, so a product family here would repeat
-- the `30514050`-in-a-product-neutral-layer mistake that 20260914000003 had to
-- correct. And `00` already means "no product family" throughout this chart;
-- a second convention for the same idea is worth less than the one that exists.
-- Per-product overlay stays available exactly as it is for premium: `30519000`
-- overriding `00519000` on the day a product declares it.
--
-- THE RECOVERIES SPLIT THREE WAYS, which is the only real gain here. R4330 took
-- ceded_death_claim, ceded_surrender and ceded_maturity_benefit and could not
-- tell them apart afterwards. The DD codes are the ones the DIRECT benefit
-- accounts already use — 20 death, 30 surrender, 32 maturity — so ceded reads
-- against direct with no translation.
--
-- CEDED PREMIUM DOES NOT SPLIT. `ceded_premium` and `yrt_premium` share
-- `00519000`. The published DD vocabulary has no coinsurance-vs-YRT axis, and
-- treaty type is a DIMENSION rather than an account subtype — `sub_account` is
-- the axis built for that. Inventing DD codes for it is a chart decision, not a
-- migration's to make.
--
-- `DD = 42` for the ceding commission is the expense/admin subtype: the
-- commission is the reinsurer's allowance for the cedant's acquisition and
-- admin cost. It is not a recovery, so it stays out of the 20/30/32 series.
--
-- NOT VERIFIED BY `make ledger-gate`, and that is a property of the feature
-- rather than an omission. `reject_unsupported` refuses any run that sets
-- `reinsurance_config` — treaty application exists in ProjectionEngine but the
-- engine binary never loads a treaty file — so no run produces a ceded
-- transaction and no baseline contains a ceded account. The gate is instead
-- three unit tests in projection_engine.rs, mutation-checked: a wrong code, a
-- typo'd code (which the builder would otherwise DROP silently), and a missing
-- reserve counterpart each fail exactly one of them.
--
-- THE LETTER CODES ARE NOT RETIRED. They carry every posting made before today,
-- which a ledger does not rewrite. What changes is that nothing reaches for
-- them by code any more: `default_account_mappings` holds none of these five,
-- so after this the reinsurance bridge was their last caller.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00519000', 'Reinsurance Premiums Ceded',           'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00419020', 'Reinsurance Recoveries - Death',       'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00419030', 'Reinsurance Recoveries - Surrender',   'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00419032', 'Reinsurance Recoveries - Maturity',    'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00419042', 'Ceding Commission Income',             'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00219000', 'Reserve Credit for Reinsurance Ceded', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00112090', 'Reinsurance Recoverables',             'Asset',     TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
