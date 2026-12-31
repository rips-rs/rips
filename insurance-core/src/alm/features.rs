//! Validated opt-in ALM feature bundle (`#601`).
//!
//! Centralizes validation of opt-in ALM features (`va_greeks`, `ul_greeks`,
//! `dynamic_hedging`, `reinsurance`, and `key_rate`) and their cross-feature
//! invariants (including `spec/reinsurance-engine-wiring` REQ-402 mutual
//! exclusions and `spec/va-dynamic-hedging` REQ-202 `va_greeks` coupling) so
//! invalid combinations are rejected in one place instead of scattered setters.

use actuarial_math::gpu::{UlGreeksConfig, VaGreeksConfig};
use actuarial_math::hedging::DynamicHedgeConfig;
use actuarial_math::reinsurance::ReinsuranceConfig;
use flexible_engine::duration_stats::KeyRateConfig;

/// Validated bundle of opt-in ALM features attached to an [`super::AlmOrchestrator`].
///
/// Construction goes through [`AlmFeatures::builder`] / [`AlmFeaturesBuilder::build`]
/// (or [`AlmFeatures::default`] for the all-off baseline), guaranteeing that:
/// - Disabled configs (`va_greeks`, `ul_greeks`, `dynamic_hedging` with
///   `enabled == false`) are normalized to `None`.
/// - Standalone config invariants (`VaGreeksConfig::validate`,
///   `UlGreeksConfig::chunk_plan`, `DynamicHedgeConfig::validate_with_va_greeks`,
///   `ReinsuranceConfig::validate`, `KeyRateConfig::validate`) hold.
/// - Cross-feature mutual exclusions (`spec/reinsurance-engine-wiring` REQ-402:
///   `reinsurance` vs. `dynamic_hedging`) hold regardless of configuration order.
#[derive(Debug, Clone, Default)]
pub struct AlmFeatures {
    va_greeks: Option<VaGreeksConfig>,
    ul_greeks: Option<UlGreeksConfig>,
    dynamic_hedging: Option<DynamicHedgeConfig>,
    reinsurance: Option<ReinsuranceConfig>,
    key_rate: Option<KeyRateConfig>,
}

/// Unvalidated builder for [`AlmFeatures`].
#[derive(Debug, Clone, Default)]
pub struct AlmFeaturesBuilder {
    va_greeks: Option<VaGreeksConfig>,
    ul_greeks: Option<UlGreeksConfig>,
    dynamic_hedging: Option<DynamicHedgeConfig>,
    reinsurance: Option<ReinsuranceConfig>,
    key_rate: Option<KeyRateConfig>,
}

impl AlmFeatures {
    /// Start building a validated [`AlmFeatures`] bundle.
    pub fn builder() -> AlmFeaturesBuilder {
        AlmFeaturesBuilder::default()
    }

    /// Convert back into an [`AlmFeaturesBuilder`] to add or replace a feature
    /// and re-validate all cross-feature invariants atomically.
    pub fn to_builder(&self) -> AlmFeaturesBuilder {
        AlmFeaturesBuilder {
            va_greeks: self.va_greeks.clone(),
            ul_greeks: self.ul_greeks.clone(),
            dynamic_hedging: self.dynamic_hedging.clone(),
            reinsurance: self.reinsurance.clone(),
            key_rate: self.key_rate,
        }
    }

    /// Single source of truth for cross-feature validation across both
    /// `RunConfig::reject_unsupported` (before the reinsurance file is parsed)
    /// and [`AlmFeaturesBuilder::build`].
    pub fn validate_combinations(
        va_greeks: Option<&VaGreeksConfig>,
        ul_greeks: Option<&UlGreeksConfig>,
        dynamic_hedging: Option<&DynamicHedgeConfig>,
        has_reinsurance: bool,
        has_krd_immunization: bool,
        has_duration_targeting: bool,
        key_rate: Option<&KeyRateConfig>,
    ) -> Result<(), String> {
        if has_reinsurance {
            Self::check_reinsurance_dynamic_hedging_exclusion(
                dynamic_hedging.is_some_and(|dh| dh.enabled),
            )?;
            if has_krd_immunization {
                return Err("reinsurance cannot be combined with \
                     reinvestment.dynamic.krd_immunization in v1 \
                     (see spec/reinsurance-engine-wiring REQ-402)"
                    .to_string());
            }
            if has_duration_targeting {
                return Err("reinsurance cannot be combined with \
                     reinvestment.dynamic.duration_targeting in v1 \
                     (see spec/reinsurance-engine-wiring REQ-402)"
                    .to_string());
            }
        }
        if let Some(vg) = va_greeks {
            vg.validate()?;
        }
        if let Some(ug) = ul_greeks
            && ug.enabled
        {
            ug.chunk_plan()?;
        }
        if let Some(dh) = dynamic_hedging
            && dh.enabled
        {
            dh.validate_with_va_greeks(va_greeks)?;
        }
        if let Some(kr) = key_rate {
            kr.validate()?;
        }
        Ok(())
    }

    /// REQ-402 guard refusing the combination of reinsurance with active dynamic
    /// VA hedging. Shared by [`Self::validate_combinations`] and
    /// [`super::reinsurance::validate_reinsurance_run`].
    pub fn check_reinsurance_dynamic_hedging_exclusion(
        dynamic_hedging_enabled: bool,
    ) -> Result<(), String> {
        if dynamic_hedging_enabled {
            return Err("reinsurance cannot be combined with dynamic_hedging in v1 \
                 (see spec/reinsurance-engine-wiring REQ-402)"
                .to_string());
        }
        Ok(())
    }

    /// Active (enabled) Variable Annuity pathwise AD Greeks configuration, if any.
    pub fn va_greeks(&self) -> Option<&VaGreeksConfig> {
        self.va_greeks.as_ref().filter(|c| c.enabled)
    }

    /// Active (enabled) Universal Life forward-mode AD Greeks configuration, if any.
    pub fn ul_greeks(&self) -> Option<&UlGreeksConfig> {
        self.ul_greeks.as_ref().filter(|c| c.enabled)
    }

    /// Active (enabled) outer-loop dynamic VA hedging configuration, if any.
    pub fn dynamic_hedging(&self) -> Option<&DynamicHedgeConfig> {
        self.dynamic_hedging.as_ref().filter(|c| c.enabled)
    }

    /// Attached reinsurance configuration, if any.
    pub fn reinsurance(&self) -> Option<&ReinsuranceConfig> {
        self.reinsurance.as_ref()
    }

    /// Configured key-rate duration settings, if any.
    pub fn key_rate(&self) -> Option<&KeyRateConfig> {
        self.key_rate.as_ref()
    }

    /// Update key-rate duration settings in place (preserves infallible setter
    /// ergonomics on `AlmOrchestrator::set_key_rate`).
    pub(super) fn set_key_rate(&mut self, config: Option<KeyRateConfig>) {
        self.key_rate = config;
    }
}

impl AlmFeaturesBuilder {
    pub fn with_va_greeks(mut self, config: VaGreeksConfig) -> Self {
        self.va_greeks = Some(config);
        self
    }

    pub fn va_greeks_opt(mut self, config: Option<VaGreeksConfig>) -> Self {
        self.va_greeks = config;
        self
    }

    pub fn with_ul_greeks(mut self, config: UlGreeksConfig) -> Self {
        self.ul_greeks = Some(config);
        self
    }

    pub fn ul_greeks_opt(mut self, config: Option<UlGreeksConfig>) -> Self {
        self.ul_greeks = config;
        self
    }

    pub fn with_dynamic_hedging(mut self, config: DynamicHedgeConfig) -> Self {
        self.dynamic_hedging = Some(config);
        self
    }

    pub fn dynamic_hedging_opt(mut self, config: Option<DynamicHedgeConfig>) -> Self {
        self.dynamic_hedging = config;
        self
    }

    pub fn with_reinsurance(mut self, config: ReinsuranceConfig) -> Self {
        self.reinsurance = Some(config);
        self
    }

    pub fn reinsurance_opt(mut self, config: Option<ReinsuranceConfig>) -> Self {
        self.reinsurance = config;
        self
    }

    pub fn with_key_rate(mut self, config: KeyRateConfig) -> Self {
        self.key_rate = Some(config);
        self
    }

    pub fn key_rate_opt(mut self, config: Option<KeyRateConfig>) -> Self {
        self.key_rate = config;
        self
    }

    /// Validate all standalone and cross-feature invariants and normalize
    /// disabled configs to `None`.
    pub fn build(self) -> Result<AlmFeatures, String> {
        if let Some(ref reins) = self.reinsurance {
            reins.validate().map_err(|e| e.to_string())?;
        }
        AlmFeatures::validate_combinations(
            self.va_greeks.as_ref(),
            self.ul_greeks.as_ref(),
            self.dynamic_hedging.as_ref(),
            self.reinsurance.is_some(),
            false,
            false,
            self.key_rate.as_ref(),
        )?;
        Ok(AlmFeatures {
            va_greeks: self.va_greeks.filter(|c| c.enabled),
            ul_greeks: self.ul_greeks.filter(|c| c.enabled),
            dynamic_hedging: self.dynamic_hedging.filter(|c| c.enabled),
            reinsurance: self.reinsurance,
            key_rate: self.key_rate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::gpu::{DeltaSeedMode, UlSensitivity};
    use actuarial_math::hedging::HedgeGreekTarget;
    use actuarial_math::reinsurance::{CoinsuranceTreaty, Treaty, TreatyAssignment};
    use chrono::NaiveDate;

    fn valid_va_greeks() -> VaGreeksConfig {
        VaGreeksConfig {
            enabled: true,
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            ..Default::default()
        }
    }

    fn valid_hedging() -> DynamicHedgeConfig {
        DynamicHedgeConfig {
            enabled: true,
            greek_target: Some(HedgeGreekTarget::Cte70),
            error_factor_e: Some(0.05),
            ..Default::default()
        }
    }

    fn valid_reinsurance() -> ReinsuranceConfig {
        ReinsuranceConfig {
            treaties: vec![Treaty::Coinsurance(CoinsuranceTreaty {
                treaty_id: "C1".to_string(),
                ceded_percentage: 0.5,
                commission_rate: None,
                effective_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                expiry_date: None,
            })],
            assignments: vec![TreatyAssignment {
                treaty_id: "C1".to_string(),
                product_codes: vec!["PROD_A".to_string()],
            }],
        }
    }

    #[test]
    fn builder_enforces_req402_hedging_and_reinsurance_exclusion_regardless_of_order() {
        let err1 = AlmFeatures::builder()
            .with_va_greeks(valid_va_greeks())
            .with_dynamic_hedging(valid_hedging())
            .with_reinsurance(valid_reinsurance())
            .build()
            .expect_err("hedging + reinsurance must fail");
        assert!(err1.contains("REQ-402"), "got: {err1}");

        let err2 = AlmFeatures::builder()
            .with_reinsurance(valid_reinsurance())
            .with_va_greeks(valid_va_greeks())
            .with_dynamic_hedging(valid_hedging())
            .build()
            .expect_err("reinsurance + hedging must fail");
        assert!(err2.contains("REQ-402"), "got: {err2}");
    }

    #[test]
    fn builder_validates_hedging_va_greeks_coupling_and_revalidates_on_to_builder() {
        let err = AlmFeatures::builder()
            .with_dynamic_hedging(valid_hedging())
            .build()
            .expect_err("hedging without va_greeks must fail");
        assert!(err.contains("va_greeks"), "got: {err}");

        let ok = AlmFeatures::builder()
            .with_va_greeks(valid_va_greeks())
            .with_dynamic_hedging(valid_hedging())
            .build()
            .expect("valid va_greeks + hedging should build");
        assert!(ok.va_greeks().is_some());
        assert!(ok.dynamic_hedging().is_some());

        // Disabling va_greeks after hedging is active must be caught on re-build.
        let disable_err = ok
            .to_builder()
            .with_va_greeks(VaGreeksConfig {
                enabled: false,
                ..Default::default()
            })
            .build()
            .expect_err("disabling va_greeks while hedging is active must fail");
        assert!(disable_err.contains("va_greeks"), "got: {disable_err}");
    }

    #[test]
    fn builder_normalizes_disabled_configs_and_validates_ul_greeks_and_key_rate() {
        let normalized = AlmFeatures::builder()
            .with_va_greeks(VaGreeksConfig {
                enabled: false,
                ..Default::default()
            })
            .with_ul_greeks(UlGreeksConfig {
                enabled: false,
                sensitivities: vec![UlSensitivity::Mortality, UlSensitivity::Mortality],
                ..Default::default()
            })
            .with_dynamic_hedging(DynamicHedgeConfig {
                enabled: false,
                ..Default::default()
            })
            .with_key_rate(KeyRateConfig::bump_and_revalue(10.0))
            .build()
            .expect("disabled configs should normalize cleanly");
        assert!(normalized.va_greeks().is_none());
        assert!(normalized.ul_greeks().is_none());
        assert!(normalized.dynamic_hedging().is_none());
        assert!(normalized.key_rate().is_some());

        let dup_ul = AlmFeatures::builder()
            .with_ul_greeks(UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::Mortality, UlSensitivity::Mortality],
                ..Default::default()
            })
            .build()
            .expect_err("duplicate UL sensitivities must fail");
        assert!(dup_ul.to_lowercase().contains("duplicate"), "got: {dup_ul}");

        let bad_kr = AlmFeatures::builder()
            .with_key_rate(KeyRateConfig::bump_and_revalue(-5.0))
            .build()
            .expect_err("negative key-rate shift_bp must fail");
        assert!(bad_kr.contains("shift_bp"), "got: {bad_kr}");
    }

    #[test]
    fn validate_combinations_enforces_reinvestment_exclusions_for_reinsurance() {
        let krd_err = AlmFeatures::validate_combinations(None, None, None, true, true, false, None)
            .expect_err("reinsurance + krd_immunization must fail");
        assert!(krd_err.contains("krd_immunization"), "got: {krd_err}");

        let dt_err = AlmFeatures::validate_combinations(None, None, None, true, false, true, None)
            .expect_err("reinsurance + duration_targeting must fail");
        assert!(dt_err.contains("duration_targeting"), "got: {dt_err}");
    }
}
