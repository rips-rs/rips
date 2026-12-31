-- A1090, Suspense - Unclassified Cash Flows.
--
-- A cash flow whose category has no account mapping used to post nothing at
-- all: the amount was computed, then dropped, and the only symptom was a
-- transaction count lower than the run implied. It now posts to A1090 against
-- the default counterpart.
--
-- This is a control account. It is SUPPOSED to read zero, and a non-zero
-- balance in a trial balance is the alert that something the run computed has
-- no accounting home — with the amount attached, which a log line does not
-- give you. Mapping the category clears it; the other side of the posting does
-- not move, so the correction is confined to the suspense line.
--
-- An ASSET rather than an expense on purpose: an unexplained amount must not
-- change reported earnings while it is unexplained. A1090 is the next free
-- code in the A10xx block after A1050.
--
-- No `default_account_mappings` row: suspense is not a transaction type. It is
-- named by the `suspense` key in [alm.accounts] (config/product_mappings.toml)
-- and by FALLBACK_ALM_ACCOUNTS, as a sibling of `cash`.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'A1090', 'Suspense - Unclassified Cash Flows', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
