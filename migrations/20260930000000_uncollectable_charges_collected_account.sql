-- Uncollectable charges collected (actuary, 2026-09-30).
--
-- Apply with:  psql ... -f <this>
--
-- 30417545 — Uncollectable Charges Collected. A charge the account value
-- cannot pay in its own month is uncollectable: it is not income, and the
-- account value carries it as the negative balance. When a later premium
-- arrives it collects that pot first, and the collection is income here.
--
-- ONE account for the pot, not a COI / expense / fee split (actuary,
-- 2026-09-30). Each charge is documented where it is collected in its own
-- month, on 30417541 / 30417542; allocating a catch-up back to the charge
-- that went unpaid would carry a queue of shortfalls for an attribution
-- nobody reads. Activates DD = 45.
--
--   catch-up          DR 30214010 account values / CR 30417545
--
-- GAAP presents it as revenue; statutory omits it with the other charge
-- income (the deduction reaches statutory through the account value line).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30417545', 'Uncollectable Charges Collected', 'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
