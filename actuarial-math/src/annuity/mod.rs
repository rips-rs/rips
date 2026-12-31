//! Annuity chassis: the deferred annuity's product declaration
//! (`spec/variable-annuity`). Its month is `policy_month::deferred_annuity::DeferredAnnuityFamily`,
//! stepped by the policy-month driver (`spec/va-driver`).
//!
//! Beside `fixed` for the reason `spec/fixed-products-in-blocks` D-1 gave:
//! the block names it through `insurance-core`, it is built from primitives
//! (asset classes, the separate-account return assumption, the mortality and
//! lapse tables), and it is not universal life. A variable annuity has one
//! account value that moves by withdrawals, fund growth, contract charges and
//! decrements, in that order, with no cost of insurance, no net amount at
//! risk and no corridor.

pub mod deferred;
pub mod fixed_template;
pub mod rila;
pub mod rila_template;
pub mod template;

pub use deferred::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec, GmabSpec,
    GmdbSpec, GmibSettlement, GmibSpec, GmmbSpec, MGSV_PREMIUM_SHARE, MgsvTerms,
    RebalancingCadence, SeparateAccountOption,
};
pub use fixed_template::{
    FixedAnnuityDefinition, FixedAnnuityTemplate, KIND as FIXED_ANNUITY_KIND,
    register_kind as register_fixed_annuity_kind,
};
pub use rila::{
    Ag54Params, RilaCrediting, RilaStrategy, ag54_interim_value, bs_binary_call, bs_call, bs_put,
    derivative_proxy,
};
pub use rila_template::{
    KIND as RILA_KIND, RilaDefinition, RilaTemplate, register_kind as register_rila_kind,
};
pub use template::{
    KIND as VA_KIND, VaDefinition, VaProductTemplate, register_kind as register_va_kind,
};

use crate::error::ActuarialResult;
use crate::product::mappings::ProductSection;

/// A deferred annuity's declaration (`spec/fixed-annuity` D-7, `spec/rila` D-1):
/// the block holds one arm for VA, FA, and RILA, and the spec it builds carries
/// the mechanics.
#[derive(Debug, Clone, PartialEq)]
pub enum DeferredAnnuityTemplate {
    Variable(Box<VaProductTemplate>),
    Fixed(FixedAnnuityTemplate),
    Rila(Box<RilaTemplate>),
}

impl DeferredAnnuityTemplate {
    /// The template a mapping section declares, or `None` when it is not a
    /// deferred annuity kind.
    pub fn from_section(code: &str, section: &ProductSection) -> ActuarialResult<Option<Self>> {
        if let Some(t) = VaProductTemplate::from_section(code, section)? {
            return Ok(Some(Self::Variable(Box::new(t))));
        }
        if let Some(t) = FixedAnnuityTemplate::from_section(code, section)? {
            return Ok(Some(Self::Fixed(t)));
        }
        Ok(RilaTemplate::from_section(code, section)?.map(|t| Self::Rila(Box::new(t))))
    }

    /// The spec for one affinity cell.
    pub fn spec_for(&self, issue_age: u32) -> DeferredAnnuitySpec {
        match self {
            Self::Variable(t) => t.spec_for(issue_age),
            Self::Fixed(t) => t.spec_for(issue_age),
            Self::Rila(t) => t.spec_for(issue_age),
        }
    }

    pub fn as_variable(&self) -> Option<&VaProductTemplate> {
        match self {
            Self::Variable(t) => Some(t),
            Self::Fixed(_) | Self::Rila(_) => None,
        }
    }

    pub fn as_fixed(&self) -> Option<&FixedAnnuityTemplate> {
        match self {
            Self::Fixed(t) => Some(t),
            Self::Variable(_) | Self::Rila(_) => None,
        }
    }

    pub fn as_rila(&self) -> Option<&RilaTemplate> {
        match self {
            Self::Rila(t) => Some(t),
            Self::Variable(_) | Self::Fixed(_) => None,
        }
    }

    /// Whether the crediting is a declared rate, read without building the
    /// spec: the block asks once per policy-month (`spec/fixed-annuity`
    /// D-7). Equal to `spec_for(_).crediting.is_declared()`.
    pub fn is_declared(&self) -> bool {
        matches!(self, Self::Fixed(_))
    }

    /// What the kind is called in a message naming a product.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Variable(_) => "variable annuity",
            Self::Fixed(_) => "fixed annuity",
            Self::Rila(_) => "registered index-linked annuity",
        }
    }
}
