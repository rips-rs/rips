//! Multi-kernel registry for GPU inner-loop reserve kernels (Issue #423, Phase 3).
//!
//! Centralizes kernel identity (`KernelId`), checked-in WGSL sources, automatic
//! schema+WGSL fingerprints, and supported [`MechanicId`] sets so:
//! - [`super::compute`] compiles one `wgpu::ComputePipeline` per registered
//!   kernel on a shared `Device`/`Queue`/bind-group layout,
//! - remote workers and dispatchers verify `(protocol_version, kernel_id,
//!   schema_fingerprint)` against the local registry, and
//! - product eligibility allow-lists check their required mechanics directly
//!   against the target kernel's declared capability set.

use std::fmt;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::generated_schema::UL_SCHEMA_FINGERPRINT;
use super::mechanics::{MechanicId, ul_supported_mechanic_ids};

/// Identifier for a compiled GPU inner-loop kernel family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelId {
    /// Standard Universal Life inner-loop kernel (13 composable UL mechanics).
    #[default]
    UlStandard,
    /// Monthly nested-stochastic Variable Annuity kernel (AG 43 / VM-21, all 19 VAMC riders).
    VariableAnnuity,
    /// Registered Index-Linked Annuity / NAIC ILVA kernel (4 strategies + AG 54 HP interim value, #446 D6).
    Rila,
    /// Indexed Universal Life kernel (fixed holding + rolling point-to-point indexed segments, #446 D6).
    Iul,
    /// Forward-mode AD (`vec4<f32>` = `[primal, Delta, Rho, Fee]`) Variable Annuity
    /// Greeks kernel (`spec/pathwise-ad-greeks`, Issue #448).
    VariableAnnuityGreeks,
    /// Forward-mode AD (`vec4<f32>` = `[primal, t0, t1, t2]`) Universal Life
    /// Greeks kernel (`spec/ad-chunking-and-ul-greeks`, wire tag `6`).
    UlStandardGreeks,
}

impl KernelId {
    /// Stable compact integer tag used in binary wire headers (`TableSet`, `ReserveBatch`).
    pub const fn wire_tag(self) -> u32 {
        match self {
            KernelId::UlStandard => 1,
            KernelId::VariableAnnuity => 2,
            KernelId::Rila => 3,
            KernelId::Iul => 4,
            KernelId::VariableAnnuityGreeks => 5,
            KernelId::UlStandardGreeks => 6,
        }
    }

    /// Decode a binary wire header tag back into a [`KernelId`].
    pub fn from_wire_tag(tag: u32) -> Result<Self, String> {
        match tag {
            1 => Ok(KernelId::UlStandard),
            2 => Ok(KernelId::VariableAnnuity),
            3 => Ok(KernelId::Rila),
            4 => Ok(KernelId::Iul),
            5 => Ok(KernelId::VariableAnnuityGreeks),
            6 => Ok(KernelId::UlStandardGreeks),
            other => Err(format!(
                "unknown kernel_id wire tag {other} (supported: 1=ul_standard, 2=variable_annuity, 3=rila, 4=iul, 5=variable_annuity_greeks, 6=ul_standard_greeks)"
            )),
        }
    }

    /// Canonical snake_case identifier string.
    pub const fn as_str(self) -> &'static str {
        match self {
            KernelId::UlStandard => "ul_standard",
            KernelId::VariableAnnuity => "variable_annuity",
            KernelId::Rila => "rila",
            KernelId::Iul => "iul",
            KernelId::VariableAnnuityGreeks => "variable_annuity_greeks",
            KernelId::UlStandardGreeks => "ul_standard_greeks",
        }
    }
}

impl fmt::Display for KernelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata, shader source, schema fingerprint, and supported mechanic set for
/// one registered GPU reserve kernel.
#[derive(Debug, Clone)]
pub struct KernelDescriptor {
    pub id: KernelId,
    pub name: &'static str,
    pub schema_fingerprint: u64,
    pub wgsl_source: &'static str,
    pub supported_mechanics: &'static [MechanicId],
}

impl KernelDescriptor {
    /// Returns `true` if `mechanic` is implemented by this kernel.
    pub fn supports(&self, mechanic: MechanicId) -> bool {
        self.supported_mechanics.contains(&mechanic)
    }

    /// Verify every mechanic in `required` is implemented by this kernel,
    /// returning the first unsupported [`MechanicId`] on failure.
    pub fn supports_all(&self, required: &[MechanicId]) -> Result<(), MechanicId> {
        for &m in required {
            if !self.supports(m) {
                return Err(m);
            }
        }
        Ok(())
    }
}

/// Deterministic FNV-1a 64-bit fingerprint over an explicit layout header and WGSL source.
const fn fnv1a_kernel_fingerprint(header: &[u8], wgsl: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    let mut i = 0;
    while i < header.len() {
        h ^= header[i] as u64;
        h = h.wrapping_mul(PRIME);
        i += 1;
    }
    let bytes = wgsl.as_bytes();
    let mut j = 0;
    while j < bytes.len() {
        h ^= bytes[j] as u64;
        h = h.wrapping_mul(PRIME);
        j += 1;
    }
    h
}

/// Process-wide registry of all compiled GPU inner-loop kernels.
pub struct KernelRegistry;

impl KernelRegistry {
    /// Return every registered kernel descriptor.
    pub fn all() -> &'static [KernelDescriptor] {
        static KERNELS: OnceLock<Vec<KernelDescriptor>> = OnceLock::new();
        KERNELS
            .get_or_init(|| {
                let va_wgsl = include_str!("va_inner_loop.wgsl");
                let va_greeks_wgsl = include_str!("va_greeks_inner_loop.wgsl");
                let ul_greeks_wgsl = include_str!("ul_greeks_inner_loop.wgsl");
                let rila_wgsl = include_str!("rila_inner_loop.wgsl");
                let iul_wgsl = include_str!("iul_inner_loop.wgsl");
                vec![
                    KernelDescriptor {
                        id: KernelId::UlStandard,
                        name: "ul_standard",
                        schema_fingerprint: UL_SCHEMA_FINGERPRINT,
                        wgsl_source: include_str!("inner_loop.wgsl"),
                        supported_mechanics: ul_supported_mechanic_ids(),
                    },
                    KernelDescriptor {
                        id: KernelId::VariableAnnuity,
                        name: "variable_annuity",
                        schema_fingerprint: fnv1a_kernel_fingerprint(
                            b"variable_annuity:176:80:64:",
                            va_wgsl,
                        ),
                        wgsl_source: va_wgsl,
                        supported_mechanics: MechanicId::ALL_VA,
                    },
                    KernelDescriptor {
                        id: KernelId::Rila,
                        name: "rila",
                        schema_fingerprint: fnv1a_kernel_fingerprint(b"rila:160:32:", rila_wgsl),
                        wgsl_source: rila_wgsl,
                        supported_mechanics: MechanicId::ALL_RILA,
                    },
                    KernelDescriptor {
                        id: KernelId::Iul,
                        name: "iul",
                        schema_fingerprint: fnv1a_kernel_fingerprint(b"iul:144:32:", iul_wgsl),
                        wgsl_source: iul_wgsl,
                        supported_mechanics: MechanicId::ALL_IUL,
                    },
                    KernelDescriptor {
                        id: KernelId::VariableAnnuityGreeks,
                        name: "variable_annuity_greeks",
                        schema_fingerprint: fnv1a_kernel_fingerprint(
                            b"variable_annuity_greeks:176:16:80:64:",
                            va_greeks_wgsl,
                        ),
                        wgsl_source: va_greeks_wgsl,
                        supported_mechanics: MechanicId::ALL_VA,
                    },
                    KernelDescriptor {
                        id: KernelId::UlStandardGreeks,
                        name: "ul_standard_greeks",
                        schema_fingerprint: fnv1a_kernel_fingerprint(
                            b"ul_standard_greeks:144:64:96:",
                            ul_greeks_wgsl,
                        ),
                        wgsl_source: ul_greeks_wgsl,
                        supported_mechanics: ul_supported_mechanic_ids(),
                    },
                ]
            })
            .as_slice()
    }

    /// Look up the descriptor for a specific [`KernelId`].
    pub fn get(id: KernelId) -> &'static KernelDescriptor {
        Self::all()
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("KernelId::{id:?} missing from KernelRegistry::all()"))
    }

    /// Validate a wire header `(kernel_id, schema_fingerprint)` against the local
    /// registry, returning a descriptive mismatch error if the sender was built
    /// with a different schema or shader IR.
    pub fn validate_wire_header(
        kernel_id: KernelId,
        schema_fingerprint: u64,
    ) -> Result<&'static KernelDescriptor, String> {
        let desc = Self::get(kernel_id);
        if schema_fingerprint != desc.schema_fingerprint {
            return Err(format!(
                "kernel '{kernel_id}' schema_fingerprint mismatch: received 0x{schema_fingerprint:016x}, \
                 expected 0x{:016x} (upgrade coordinator and workers together)",
                desc.schema_fingerprint
            ));
        }
        Ok(desc)
    }

    /// Verify every required [`MechanicId`] is supported by `kernel_id`.
    pub fn supports_all_mechanics(
        kernel_id: KernelId,
        required: &[MechanicId],
    ) -> Result<(), MechanicId> {
        Self::get(kernel_id).supports_all(required)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::schema::{compute_schema_fingerprint, ul_kernel_schema};

    #[test]
    fn ul_standard_descriptor_matches_schema_fingerprint_and_mechanics() {
        let desc = KernelRegistry::get(KernelId::UlStandard);
        assert_eq!(desc.id, KernelId::UlStandard);
        assert_eq!(desc.name, "ul_standard");
        let computed = compute_schema_fingerprint(&ul_kernel_schema(), desc.wgsl_source);
        assert_eq!(desc.schema_fingerprint, computed);
        assert_eq!(desc.supported_mechanics.len(), MechanicId::ALL_UL.len());
        assert!(
            KernelRegistry::supports_all_mechanics(KernelId::UlStandard, MechanicId::ALL_UL)
                .is_ok()
        );
    }

    #[test]
    fn variable_annuity_descriptor_registers_all_va_mechanics_and_rejects_ul_mechanics() {
        let desc = KernelRegistry::get(KernelId::VariableAnnuity);
        assert_eq!(desc.id, KernelId::VariableAnnuity);
        assert_eq!(desc.name, "variable_annuity");
        assert_eq!(desc.supported_mechanics, MechanicId::ALL_VA);
        assert!(
            KernelRegistry::supports_all_mechanics(KernelId::VariableAnnuity, MechanicId::ALL_VA)
                .is_ok()
        );
        assert_eq!(
            KernelRegistry::supports_all_mechanics(
                KernelId::VariableAnnuity,
                &[MechanicId::CoreAccountValue]
            ),
            Err(MechanicId::CoreAccountValue)
        );
        assert_eq!(
            KernelRegistry::supports_all_mechanics(
                KernelId::UlStandard,
                &[MechanicId::VaSeparateAccount]
            ),
            Err(MechanicId::VaSeparateAccount)
        );
        assert!(
            KernelRegistry::validate_wire_header(
                KernelId::VariableAnnuity,
                desc.schema_fingerprint
            )
            .is_ok()
        );
    }

    #[test]
    fn wire_header_validation_accepts_match_and_rejects_mismatch() {
        let desc = KernelRegistry::get(KernelId::UlStandard);
        assert!(
            KernelRegistry::validate_wire_header(KernelId::UlStandard, desc.schema_fingerprint)
                .is_ok()
        );
        let err =
            KernelRegistry::validate_wire_header(KernelId::UlStandard, desc.schema_fingerprint ^ 1)
                .unwrap_err();
        assert!(
            err.contains("schema_fingerprint mismatch") && err.contains("ul_standard"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rila_and_iul_descriptors_register_mechanics_and_validate_wire_headers() {
        for (id, name, expected) in [
            (KernelId::Rila, "rila", MechanicId::ALL_RILA),
            (KernelId::Iul, "iul", MechanicId::ALL_IUL),
        ] {
            let desc = KernelRegistry::get(id);
            assert_eq!(desc.id, id);
            assert_eq!(desc.name, name);
            assert_eq!(desc.supported_mechanics, expected);
            assert!(KernelRegistry::supports_all_mechanics(id, expected).is_ok());
            assert!(KernelRegistry::validate_wire_header(id, desc.schema_fingerprint).is_ok());
            assert_eq!(KernelId::from_wire_tag(id.wire_tag()), Ok(id));
        }
        assert_eq!(
            KernelRegistry::supports_all_mechanics(
                KernelId::Rila,
                &[MechanicId::IulIndexedSegment]
            ),
            Err(MechanicId::IulIndexedSegment)
        );
        assert_eq!(
            KernelRegistry::supports_all_mechanics(KernelId::Iul, &[MechanicId::RilaIndexLinked]),
            Err(MechanicId::RilaIndexLinked)
        );
    }

    #[test]
    fn kernel_id_wire_tag_and_serde_round_trip() {
        assert_eq!(
            KernelId::from_wire_tag(KernelId::UlStandard.wire_tag()),
            Ok(KernelId::UlStandard)
        );
        assert!(KernelId::from_wire_tag(0).is_err());
        assert!(KernelId::from_wire_tag(99).is_err());
        let json = serde_json::to_string(&KernelId::UlStandard).unwrap();
        assert_eq!(json, "\"ul_standard\"");
        let parsed: KernelId = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, KernelId::UlStandard);

        let g_desc = KernelRegistry::get(KernelId::VariableAnnuityGreeks);
        assert_eq!(g_desc.id.wire_tag(), 5);
        assert_eq!(
            KernelId::from_wire_tag(5),
            Ok(KernelId::VariableAnnuityGreeks)
        );
        assert_eq!(g_desc.name, "variable_annuity_greeks");
        assert_eq!(g_desc.supported_mechanics, MechanicId::ALL_VA);
        assert!(
            KernelRegistry::validate_wire_header(
                KernelId::VariableAnnuityGreeks,
                g_desc.schema_fingerprint
            )
            .is_ok()
        );

        let ul_g_desc = KernelRegistry::get(KernelId::UlStandardGreeks);
        assert_eq!(ul_g_desc.id.wire_tag(), 6);
        assert_eq!(KernelId::from_wire_tag(6), Ok(KernelId::UlStandardGreeks));
        assert_eq!(ul_g_desc.name, "ul_standard_greeks");
        assert_eq!(ul_g_desc.supported_mechanics, ul_supported_mechanic_ids());
        assert!(
            KernelRegistry::validate_wire_header(
                KernelId::UlStandardGreeks,
                ul_g_desc.schema_fingerprint
            )
            .is_ok()
        );
    }
}
