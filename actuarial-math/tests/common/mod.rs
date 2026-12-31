//! Shared clean-room MIT VA product mappings fixture for `actuarial-math` integration tests.
//!
//! Declares `VA_GROWTH`, `VA_US_S`, `VAMC_BASE`, and all 19 `VAMC_*` archetypes inline
//! so integration tests do not depend on internal root `config/product_mappings.toml`.

#![allow(dead_code)]

use actuarial_math::product::mappings::ProductMappingConfig;

pub fn va_test_product_mappings() -> ProductMappingConfig {
    ProductMappingConfig::parse(
        r#"
[products.VA_GROWTH]
kind = "variable_annuity"
inforce_types = ["VariableAnnuity"]
[products.VA_GROWTH.params]
me_rate = 0.0120
admin_rate = 0.0015
surrender_charge = [0.07, 0.06, 0.05, 0.04, 0.03]
free_withdrawal_pct = 0.10
[products.VA_GROWTH.params.gmdb]
elected = false
fee_rate = 0.0040
[[products.VA_GROWTH.params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08
[[products.VA_GROWTH.params.investment_option]]
class = "FixedIncome"
expense = 0.0035
return = 0.045
[products.VA_GROWTH.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GROWTH.accounts]
cash = "00110100"

[products.VA_US_S]
kind = "variable_annuity"
inforce_types = []
[products.VA_US_S.params]
me_rate = 0.0100
admin_rate = 0.0030
surrender_charge = [0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
free_withdrawal_pct = 0.10
[products.VA_US_S.params.gmdb]
elected = true
fee_rate = 0.0
[[products.VA_US_S.params.investment_option]]
class = "Equity"
expense = 0.0095
return = 0.06167781186449828
[[products.VA_US_S.params.investment_option]]
class = "FixedIncome"
expense = 0.0065
return = 0.02426576794540325
[products.VA_US_S.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_US_S.accounts]
cash = "00110100"

[product_templates.VAMC_BASE]
kind = "variable_annuity"
[product_templates.VAMC_BASE.params]
me_rate = 0.0200
admin_rate = 0.0
surrender_charge = []
free_withdrawal_pct = 0.0
rebalancing = "never"
[[product_templates.VAMC_BASE.params.investment_option]]
class = "Equity"
expense = 0.0040
return = 0.084405
[[product_templates.VAMC_BASE.params.investment_option]]
class = "InternationalEquity"
expense = 0.0060
return = 0.051021
[[product_templates.VAMC_BASE.params.investment_option]]
class = "FixedIncome"
expense = 0.0080
return = 0.045663
[[product_templates.VAMC_BASE.params.investment_option]]
class = "MoneyMarket"
expense = 0.0010
return = 0.0264
[product_templates.VAMC_BASE.params.allocation]
Equity = 0.40
InternationalEquity = 0.20
FixedIncome = 0.20
MoneyMarket = 0.20
[product_templates.VAMC_BASE.accounts]
cash = "00110100"

[products.VAMC_DBRP]
extends = "VAMC_BASE"
[products.VAMC_DBRP.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"

[products.VAMC_DBRU]
extends = "VAMC_BASE"
[products.VAMC_DBRU.params.gmdb]
elected = true
fee_rate = 0.0035
fee_frequency = "annual"
fee_basis = "account_value"
growth = { kind = "roll_up", rate = 0.05 }

[products.VAMC_DBSU]
extends = "VAMC_BASE"
[products.VAMC_DBSU.params.gmdb]
elected = true
fee_rate = 0.0035
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"

[products.VAMC_WBRP]
extends = "VAMC_BASE"
[products.VAMC_WBRP.params.gmdb]
elected = false
fee_rate = 0.0
[products.VAMC_WBRP.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0065
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"
withdrawal_start_age = 20
[[products.VAMC_WBRP.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.VAMC_WBRU]
extends = "VAMC_BASE"
[products.VAMC_WBRU.params.gmdb]
elected = false
fee_rate = 0.0
[products.VAMC_WBRU.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0075
fee_frequency = "annual"
fee_basis = "account_value"
growth = { kind = "roll_up", rate = 0.05 }
withdrawal_start_age = 20
[[products.VAMC_WBRU.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.VAMC_WBSU]
extends = "VAMC_BASE"
[products.VAMC_WBSU.params.gmdb]
elected = false
fee_rate = 0.0
[products.VAMC_WBSU.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0075
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
withdrawal_start_age = 20
[[products.VAMC_WBSU.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.VAMC_DBWB]
extends = "VAMC_BASE"
[products.VAMC_DBWB.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
[products.VAMC_DBWB.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0065
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
withdrawal_start_age = 20
[[products.VAMC_DBWB.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.VAMC_ABRP]
extends = "VAMC_BASE"
[products.VAMC_ABRP.params.gmab]
elected = true
fee_rate = 0.0050
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"
default_term_years = 15
auto_renew = true

[products.VAMC_ABRU]
extends = "VAMC_BASE"
[products.VAMC_ABRU.params.gmab]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = { kind = "roll_up", rate = 0.05 }
default_term_years = 15
auto_renew = true

[products.VAMC_ABSU]
extends = "VAMC_BASE"
[products.VAMC_ABSU.params.gmab]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15
auto_renew = true

[products.VAMC_DBAB]
extends = "VAMC_BASE"
[products.VAMC_DBAB.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
[products.VAMC_DBAB.params.gmab]
elected = true
fee_rate = 0.0050
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15
auto_renew = true

[products.VAMC_MBRP]
extends = "VAMC_BASE"
[products.VAMC_MBRP.params.gmmb]
elected = true
fee_rate = 0.0050
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"
default_term_years = 15

[products.VAMC_MBRU]
extends = "VAMC_BASE"
[products.VAMC_MBRU.params.gmmb]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = { kind = "roll_up", rate = 0.05 }
default_term_years = 15

[products.VAMC_MBSU]
extends = "VAMC_BASE"
[products.VAMC_MBSU.params.gmmb]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15

[products.VAMC_DBMB]
extends = "VAMC_BASE"
[products.VAMC_DBMB.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
[products.VAMC_DBMB.params.gmmb]
elected = true
fee_rate = 0.0050
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15

[products.VAMC_IBRP]
extends = "VAMC_BASE"
[products.VAMC_IBRP.params.gmib]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"
default_term_years = 15
guaranteed_rate = 0.05
settlement = "lump_sum_pv"

[products.VAMC_IBRU]
extends = "VAMC_BASE"
[products.VAMC_IBRU.params.gmib]
elected = true
fee_rate = 0.0070
fee_frequency = "annual"
fee_basis = "account_value"
growth = { kind = "roll_up", rate = 0.05 }
default_term_years = 15
guaranteed_rate = 0.05
settlement = "lump_sum_pv"

[products.VAMC_IBSU]
extends = "VAMC_BASE"
[products.VAMC_IBSU.params.gmib]
elected = true
fee_rate = 0.0070
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15
guaranteed_rate = 0.05
settlement = "lump_sum_pv"

[products.VAMC_DBIB]
extends = "VAMC_BASE"
[products.VAMC_DBIB.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
[products.VAMC_DBIB.params.gmib]
elected = true
fee_rate = 0.0060
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
default_term_years = 15
guaranteed_rate = 0.05
settlement = "lump_sum_pv"
"#,
    )
    .expect("inline VA test product mappings must parse")
}
