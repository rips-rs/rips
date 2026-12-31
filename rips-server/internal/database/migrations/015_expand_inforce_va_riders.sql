-- Expands `inforce_va` with per-policy maturity date, GMMB/GMIB guarantee
-- bases, GMWB remaining withdrawal balance, and per-policy rider rate
-- overrides (`spec/va-rider-extensions` FR-4, D-4).
--
-- `gmwb_base` carries the withdrawal-rate base (`gbAmt` in VAMC, which may
-- grow via roll-up or step-up), while `gmwb_balance` carries the remaining
-- cumulative guaranteed withdrawal pool (`gmwbBalance`). All columns are
-- nullable so existing loads (`load_id = 1`, etc.) behave identically.
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS maturity_date DATE NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS gmmb_base DECIMAL(18, 2) NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS gmib_base DECIMAL(18, 2) NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS gmwb_balance DECIMAL(18, 2) NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS gmwb_withdrawal_rate DECIMAL(10, 6) NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS rollup_rate DECIMAL(10, 6) NULL;
ALTER TABLE inforce_va ADD COLUMN IF NOT EXISTS cumulative_withdrawals DECIMAL(18, 2) NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'inforce_va_rider_rates_chk'
    ) THEN
        ALTER TABLE inforce_va ADD CONSTRAINT inforce_va_rider_rates_chk
            CHECK (
                (gmmb_base IS NULL OR gmmb_base >= 0)
                AND (gmib_base IS NULL OR gmib_base >= 0)
                AND (gmwb_balance IS NULL OR gmwb_balance >= 0)
                AND (gmwb_withdrawal_rate IS NULL OR (gmwb_withdrawal_rate >= 0 AND gmwb_withdrawal_rate <= 1))
                AND (rollup_rate IS NULL OR (rollup_rate >= 0 AND rollup_rate <= 1))
                AND (cumulative_withdrawals IS NULL OR cumulative_withdrawals >= 0)
            );
    END IF;
END $$;
