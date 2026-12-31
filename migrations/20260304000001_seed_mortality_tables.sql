-- Seed: Gompertz-like mortality table matching existing test/demo formula.
--
-- Formula: rate = 0.0005 + 0.00003 * attained_age^2 / 1000
-- where attained_age = issue_age + policy_year - 1
--
-- Ages 20-70, 40 policy years (2040 rows).

INSERT INTO mortality_tables (table_name, description, min_age, max_age, max_year)
VALUES (
    'GOMPERTZ_DEMO',
    'Gompertz-like table for demos/tests: qx = 0.0005 + 0.00003 * attained_age^2 / 1000',
    20, 70, 40
)
ON CONFLICT (table_name) DO NOTHING;

-- Generate dense rate data using generate_series.
INSERT INTO mortality_rates (table_id, issue_age, policy_year, rate)
SELECT
    mt.id,
    a.age,
    y.year,
    LEAST(0.0005 + 0.00003 * POWER(a.age + y.year - 1, 2) / 1000.0, 1.0)
FROM
    mortality_tables mt,
    generate_series(20, 70) AS a(age),
    generate_series(1, 40)  AS y(year)
WHERE mt.table_name = 'GOMPERTZ_DEMO'
ON CONFLICT (table_id, issue_age, policy_year) DO NOTHING;
