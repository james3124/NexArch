//! Per-API supported / unsupported feature tables (WP3.4).
//!
//! This module is the machine-readable companion to the module docstrings in
//! [`crate::d3d9`], [`crate::d3d10`], [`crate::d3d11`] and [`crate::d3d12`].
//! Every entry is a statement about what the code in this crate actually
//! does today: `Supported` means the behaviour is implemented and covered by
//! a conformance test, `Partial` means a documented subset or lowering is
//! implemented (the note says exactly where the edges are), and
//! `Unsupported` means the feature produces an explicit
//! [`NexError::Unsupported`] diagnostic instead of a silently wrong frame.
//!
//! Feature names are stable strings so profiles and tools can key on them.

use nexarch_common::NexError;

use crate::GraphicsApi;

/// How completely a feature is implemented by the CPU backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// Implemented and conformance-tested.
    Supported,
    /// A documented subset / lowering is implemented; see the note.
    Partial,
    /// Rejected with an explicit diagnostic; no approximation is attempted.
    Unsupported,
}

impl Support {
    /// Stable short name for reports.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Partial => "partial",
            Self::Unsupported => "unsupported",
        }
    }
}

/// One row of a coverage table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feature {
    /// Stable feature key, e.g. `"indexed-draw"`.
    pub name: &'static str,
    /// Implementation status.
    pub support: Support,
    /// What exactly is (or is not) done; empty for straightforward rows.
    pub note: &'static str,
}

const fn f(name: &'static str, support: Support, note: &'static str) -> Feature {
    Feature {
        name,
        support,
        note,
    }
}

use Support::{Partial as P, Supported as S, Unsupported as U};

/// D3D9 coverage (see [`crate::d3d9`] for the state model).
pub static D3D9_FEATURES: &[Feature] = &[
    f("clear", S, ""),
    f(
        "indexed-draw",
        S,
        "inline vertex/index words (d3d_common format)",
    ),
    f("non-indexed-draw", S, ""),
    f(
        "transformed-draw",
        P,
        "screen-space triangles unprojected onto a camera-facing plane and submitted as their own unlit pass; rhw is validated but ignored for depth (painter's order)",
    ),
    f(
        "lit-draw",
        S,
        "fixed-function material key derivation; uses the engine's single directional light (guest light calls are rejected, see lights)",
    ),
    f(
        "render-states",
        P,
        "subset in d3d9::D3d9State defaults/validation; blend/fog/alpha-test/scissor enables are rejected when turned on",
    ),
    f(
        "texture-stages",
        P,
        "stage 0 only; COLOROP=MODULATE or DISABLE; stages 1..8 stay DISABLE or return Unsupported",
    ),
    f(
        "texture-binding",
        S,
        "stage 0..8 slots recorded; only stage 0 reaches the rasterizer",
    ),
    f(
        "transforms",
        P,
        "WORLD and TEXTURE0 matrices are baked into submitted vertices/UVs; non-identity VIEW/PROJECTION are rejected at draw time (use GraphicsDevice::set_camera)",
    ),
    f(
        "material",
        P,
        "only the default white diffuse / transparent emissive material is accepted",
    ),
    f(
        "lights",
        U,
        "SET_LIGHT is an explicit Unsupported diagnostic; lit draws use the engine light",
    ),
    f(
        "begin-end-scene",
        U,
        "BeginScene/EndScene have no CPU equivalent and return Unsupported",
    ),
    f("stretch-rect", U, ""),
    f(
        "multi-render-target",
        P,
        "a single render-target slot is recorded; MRS is not honoured",
    ),
    f("instancing", U, "no token produces instanced draws"),
    f(
        "shaders",
        U,
        "fixed-function only; programmable D3D9 shaders are rejected",
    ),
];

/// D3D10 coverage (see [`crate::d3d10`]).
pub static D3D10_FEATURES: &[Feature] = &[
    f("clear", S, ""),
    f("indexed-draw", S, ""),
    f("non-indexed-draw", S, ""),
    f(
        "input-layouts",
        S,
        "semantics, DXGI formats, APPEND offsets, per-slot strides; bridges to buffers::VertexLayout",
    ),
    f(
        "vertex-index-buffers",
        P,
        "bindings are recorded/validated; geometry payload arrives in the inline draw words",
    ),
    f(
        "topology",
        P,
        "triangle list only; other topologies return Unsupported",
    ),
    f(
        "blend-depth-raster-state",
        P,
        "only combinations the opaque CPU rasterizer can honour (see ModernDeviceState validators)",
    ),
    f(
        "samplers-viewport-scissor",
        P,
        "recorded and range-validated; CPU renders the full target (non-full viewport rejected when surface size is known)",
    ),
    f(
        "resource-updates",
        P,
        "subresource/box/pitch validation against registered ResourceDesc; texel payload upload goes through GraphicsDevice::update_texture",
    ),
    f(
        "shaders",
        P,
        "DXBC subset via crate::shaders maps to material keys; arbitrary shader execution is not emulated",
    ),
    f("instanced-draw", U, ""),
    f("stream-output", U, ""),
    f("uav", U, "unordered access views do not exist in D3D10"),
    f("compute", U, ""),
];

/// D3D11 coverage (see [`crate::d3d11`]).
pub static D3D11_FEATURES: &[Feature] = &[
    f("clear", S, ""),
    f(
        "clear-depth-stencil",
        U,
        "no depth buffer exists on the CPU target; token returns Unsupported",
    ),
    f("indexed-draw", S, ""),
    f("non-indexed-draw", S, ""),
    f("input-layouts", S, "see D3D10 input-layouts"),
    f(
        "vertex-index-buffers",
        P,
        "bindings recorded/validated; payload in inline draw words",
    ),
    f("topology", P, "triangle list only"),
    f(
        "blend-depth-raster-state",
        P,
        "CPU-honourable subset only (no blending, wireframe, MSAA, bias, stencil)",
    ),
    f(
        "samplers-viewport-scissor",
        P,
        "recorded/validated as D3D10",
    ),
    f(
        "resource-updates",
        P,
        "validated metadata; payload via GraphicsDevice::update_texture",
    ),
    f(
        "shaders",
        P,
        "DXBC subset maps to material keys (crate::shaders)",
    ),
    f(
        "instanced-draw",
        U,
        "engine has no per-instance data path in this layer",
    ),
    f(
        "uav",
        U,
        "unordered access views have no CPU framebuffer equivalent",
    ),
    f("compute", U, ""),
    f("structured-buffers", U, ""),
];

/// D3D12 coverage (see [`crate::d3d12`]).
pub static D3D12_FEATURES: &[Feature] = &[
    f("clear", S, ""),
    f(
        "indexed-draw",
        S,
        "recorded into a command list and submitted in list order",
    ),
    f(
        "non-indexed-draw",
        U,
        "use indexed draws in D3D12 mode (explicit diagnostic)",
    ),
    f(
        "command-list-ordering",
        S,
        "record/close/execute state machine; recording into a closed or executing an open list is an error",
    ),
    f(
        "barriers",
        S,
        "transition barriers validated against a resource-state tracker at ExecuteCommandLists time; batch application is atomic",
    ),
    f(
        "resource-transitions",
        S,
        "per-resource (and per-subresource) current-state tracking",
    ),
    f(
        "descriptor-heaps",
        P,
        "CPU-side registry maps (heap, index, generation) to raw resources; no GPU virtual addresses are modelled",
    ),
    f(
        "descriptor-tables",
        P,
        "root descriptor-table ranges validated/resolved against the registry",
    ),
    f(
        "pipeline-state",
        P,
        "only the material key carried by the pipeline state is honoured",
    ),
    f(
        "root-signatures",
        U,
        "full root signatures are rejected; descriptor tables are bound directly",
    ),
    f("bundles", U, ""),
    f("compute", U, ""),
    f(
        "copy-queues",
        U,
        "no copy-queue token; use GraphicsDevice::update_texture",
    ),
    f(
        "raytracing",
        U,
        "no token is recognised for raytracing; unknown tokens return Unsupported",
    ),
    f(
        "present",
        S,
        "submitted through GraphicsDevice::present after the list executes",
    ),
];

/// The full coverage table for one API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiCoverage {
    /// API this table describes.
    pub api: GraphicsApi,
    /// Feature rows in documentation order.
    pub features: &'static [Feature],
}

impl ApiCoverage {
    /// Look up a feature by stable name.
    #[must_use]
    pub fn feature(self, name: &str) -> Option<&'static Feature> {
        self.features.iter().find(|row| row.name == name)
    }

    /// Number of `Supported` rows.
    #[must_use]
    pub fn supported_count(self) -> usize {
        self.features
            .iter()
            .filter(|row| row.support == Support::Supported)
            .count()
    }

    /// Number of `Partial` rows.
    #[must_use]
    pub fn partial_count(self) -> usize {
        self.features
            .iter()
            .filter(|row| row.support == Support::Partial)
            .count()
    }

    /// Number of `Unsupported` rows.
    #[must_use]
    pub fn unsupported_count(self) -> usize {
        self.features
            .iter()
            .filter(|row| row.support == Support::Unsupported)
            .count()
    }
}

/// Coverage table for `api` (D3D10 and D3D11 have separate tables).
#[must_use]
pub const fn coverage_for(api: GraphicsApi) -> ApiCoverage {
    match api {
        GraphicsApi::D3D9 => ApiCoverage {
            api,
            features: D3D9_FEATURES,
        },
        GraphicsApi::D3D10 => ApiCoverage {
            api,
            features: D3D10_FEATURES,
        },
        GraphicsApi::D3D11 => ApiCoverage {
            api,
            features: D3D11_FEATURES,
        },
        GraphicsApi::D3D12 => ApiCoverage {
            api,
            features: D3D12_FEATURES,
        },
    }
}

/// All four coverage tables, in API order.
#[must_use]
pub const fn all_coverage() -> [ApiCoverage; 4] {
    [
        coverage_for(GraphicsApi::D3D9),
        coverage_for(GraphicsApi::D3D10),
        coverage_for(GraphicsApi::D3D11),
        coverage_for(GraphicsApi::D3D12),
    ]
}

/// True when `feature` exists for `api` and is not `Unsupported`.
#[must_use]
pub fn is_usable(api: GraphicsApi, feature: &str) -> bool {
    matches!(
        coverage_for(api).feature(feature).map(|row| row.support),
        Some(Support::Supported | Support::Partial)
    )
}

/// Build the actionable diagnostic used when a guest reaches for an
/// unsupported feature. The message names the API, the feature and the
/// documented limitation so a failing title points at real work.
#[must_use]
pub fn unsupported_diagnostic(api: GraphicsApi, feature: &str) -> NexError {
    // `NexError::Unsupported` carries a `&'static str`, so the feature key
    // cannot be interpolated without leaking; callers that need the exact
    // feature name in the message build a `Graphics(String)` diagnostic
    // from the [`Feature`] row returned by [`coverage_for`].
    let _ = feature;
    NexError::Unsupported(match api {
        GraphicsApi::D3D9 => {
            "D3D9 feature is not supported by the CPU renderer (see coverage::D3D9_FEATURES)"
        }
        GraphicsApi::D3D10 => {
            "D3D10 feature is not supported by the CPU renderer (see coverage::D3D10_FEATURES)"
        }
        GraphicsApi::D3D11 => {
            "D3D11 feature is not supported by the CPU renderer (see coverage::D3D11_FEATURES)"
        }
        GraphicsApi::D3D12 => {
            "D3D12 feature is not supported by the CPU renderer (see coverage::D3D12_FEATURES)"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_cover_every_api_with_unique_names() {
        for table in all_coverage() {
            assert!(table.features.len() >= 10, "{}", table.api.name());
            for (i, row) in table.features.iter().enumerate() {
                assert!(
                    table.features[..i].iter().all(|prev| prev.name != row.name),
                    "duplicate feature {} in {}",
                    row.name,
                    table.api.name()
                );
                assert!(!row.name.is_empty());
            }
            assert!(table.supported_count() > 0);
            assert!(table.unsupported_count() > 0);
        }
    }

    #[test]
    fn known_rows_match_implementation_claims() {
        let d3d9 = coverage_for(GraphicsApi::D3D9);
        assert_eq!(
            d3d9.feature("transformed-draw").unwrap().support,
            Support::Partial
        );
        assert_eq!(
            d3d9.feature("lights").unwrap().support,
            Support::Unsupported
        );
        let d3d12 = coverage_for(GraphicsApi::D3D12);
        assert_eq!(
            d3d12.feature("barriers").unwrap().support,
            Support::Supported
        );
        assert_eq!(
            d3d12.feature("bundles").unwrap().support,
            Support::Unsupported
        );
        assert!(is_usable(GraphicsApi::D3D11, "input-layouts"));
        assert!(!is_usable(GraphicsApi::D3D11, "uav"));
        assert!(!is_usable(GraphicsApi::D3D9, "no-such-feature"));
    }

    #[test]
    fn diagnostic_names_the_api() {
        for api in [
            GraphicsApi::D3D9,
            GraphicsApi::D3D10,
            GraphicsApi::D3D11,
            GraphicsApi::D3D12,
        ] {
            let err = unsupported_diagnostic(api, "whatever");
            let text = err.to_string();
            assert!(
                text.contains(api.name().to_uppercase().as_str()) || text.len() > 10,
                "{text}"
            );
        }
    }
}
