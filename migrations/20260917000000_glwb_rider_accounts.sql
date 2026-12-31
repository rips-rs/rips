-- The GLWB rider's two accounts (spec/glwb-rider FR-7).
--
-- Apply with:  psql ... -f <this>
--
-- 40417544 — Rider Fee Income. A fee charged on a GUARANTEED BENEFIT BASE is
-- not the charge on an account value that 40417542 carries: it buys an
-- insurance guarantee rather than the administration of a fund, it goes on
-- being owed when the fund does not, and a reserve for that guarantee will ask
-- what was collected for it. BOTH rider fees land here — the GMDB's moves off
-- 40417542 with the GLWB's (actuary, 2026-09-17) — kept apart by sub_account,
-- because the same treatment sliced by which rider is a sub-account and not an
-- account. Activates DD = 44 (rider fee).
--
-- 40517000 — Guaranteed Living Benefit Payments. The insurer's own money, paid
-- under the rider once the account value is gone. NOT a withdrawal: a
-- withdrawal moves the policyholder's balance and settles against 40214010,
-- and here there is no balance left to move. One account for both would hide
-- exactly the distinction a VM-21 reserve asks about first. Activates CC = 70
-- (annuity and living benefits), the ASC 944 5030 annuity-benefit concept.
--
--   rider fee          DR 40214010 account values / CR 40417544 (sub-accounts gmdb / glwb)
--   living benefit     DR 40517000               / CR 00110100 cash
--
-- After this, 40417542 carries M&E and administration only; a VA run's
-- expense_charges falls by the GMDB fee and 40417544 carries it. No total
-- changes and no checked-in ledger baseline holds a VA posting.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40417544', 'Rider Fee Income - Annuity',                   'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40517000', 'Guaranteed Living Benefit Payments - Annuity', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
