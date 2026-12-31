-- Seed default transaction-type -> account-code mappings
INSERT INTO default_account_mappings (id, transaction_type, account_code) VALUES
    (gen_random_uuid(), 'premium',            'R4010'),
    (gen_random_uuid(), 'death_claim',        'X5010'),
    (gen_random_uuid(), 'surrender',          'X5010'),
    (gen_random_uuid(), 'reserve_change',     'L2010'),
    (gen_random_uuid(), 'cash',               'A1010'),
    (gen_random_uuid(), 'commission',         'X5020'),
    (gen_random_uuid(), 'dac_amort',          'X5030'),
    (gen_random_uuid(), 'investment_income',  'R4020');
