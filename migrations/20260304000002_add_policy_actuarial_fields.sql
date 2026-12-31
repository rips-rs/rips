-- Migration: Add actuarial fields to policies table for projection input.
--
-- All columns are nullable so existing rows get NULLs.
-- Policies missing these fields are skipped at projection time with a warning.

ALTER TABLE policies
ADD COLUMN issue_age      INT,
ADD COLUMN face_amount    DECIMAL(18, 2),
ADD COLUMN annual_premium DECIMAL(18, 2),
ADD COLUMN gender         VARCHAR(10),
ADD COLUMN risk_class     VARCHAR(20);
