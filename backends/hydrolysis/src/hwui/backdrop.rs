//! Within-window `Material` backdrop groups on the HWUI render target
//! (water-rs/waterui#1899).
//!
//! # Realization
//!
//! Android's public `RenderNode` API (SDK 34–37) provides
//! `RenderNode.setRenderEffect(RenderEffect)` — which filters a node's own
//! display list — and no public backdrop-filter primitive
//! (`setBackdropRenderEffect` does not exist in the SDK). HWUI therefore
//! realizes each within-window `Material` group (`Regular`, `Thick`,
//! `UltraThick`) with the platform's own retained `RenderNode` and
//! `RenderEffect` primitives:
//!
//! 1. One quarter-resolution capture `RenderNode` per active group records the
//!    window clear colour (when capturing at the surface root) followed by the
//!    retained `RenderNode`s painted strictly beneath the member — or beneath
//!    the `.material_group()` anchor layer when scoped — over the union of the
//!    group's clipped members expanded by the blur halo (`3σ`, clamped to the
//!    install canvas bounds).
//! 2. One two-stage `RenderEffect` chain runs on that capture node in the exact
//!    colour-then-blur order recorded on water-rs/waterui#1854:
//!    - [`effect_kind::LUMA_CURVE`]: `luma_curve.agsl` `RuntimeShader`, which
//!      converts through `toLinearSrgb` and the mirrored IEC 61966-2-1 sRGB
//!      transfer so the BT.709 luma, cubic Bézier tone curve, chroma scaling,
//!      and luminance offset execute in encoded sRGB even on Display P3
//!      surfaces;
//!    - [`effect_kind::BLUR`]: `RenderEffect.createBlurEffect(r, r, CLAMP)`
//!      with `r = (σ_capture - 0.5) / 0.57735` inverting Skia's
//!      `Blur::convertRadiusToSigma`, where
//!      `σ_capture = sigma_pt * density * capture_scale`.
//! 3. Each member layer draws the filtered capture `RenderNode` scaled back
//!    into its local coordinate space under its own clip, beneath its own
//!    content and children.
//!
//! # Platform limitations
//!
//! Capabilities the Android HWUI platform cannot express are refused honestly
//! or documented here without silent fallbacks:
//!
//! - **Custom WGSL backdrop shaders / `ChromeMaterial`:** HWUI has no WGSL
//!   backdrop-shader pipeline. `LayerTarget::mount_chrome` reports a contract
//!   violation (`BACKDROP_SHADER_REFUSAL`) and [`Encoder`](super::Encoder)
//!   refuses any [`BackdropSample`] carrying a per-member effect or a non-zero
//!   outer extent (`HwuiError::Unsupported`).
//! - **Projective (3D perspective) transforms:** Sampling a flat capture
//!   requires an invertible affine transform from a material member (and each
//!   spine ancestor between the install canvas and the capture stop) to the
//!   install canvas; a projective pose fails with `HwuiError::Unsupported`.
//! - **External `SurfaceFlinger` surfaces behind a material:** A `RenderNode`
//!   capture replays HWUI display lists and `RenderNode`-backed platform-view
//!   portals, but cannot read back external hardware layers (`SurfaceView`,
//!   hardware video planes, or `TextureView` overlays composited outside the
//!   `RenderNode` tree).
//! - **Encoded-space blur on wide-gamut windows:** `luma_curve.agsl` operates
//!   in exact encoded sRGB regardless of surface gamut, while
//!   `RenderEffect.createBlurEffect` blurs in the `RenderNode`'s encoded
//!   surface space (encoded sRGB on standard surfaces, encoded Display P3 on
//!   wide-gamut surfaces).
//! - **Behind-window `Material` (`UltraThin`, `Thin`):** Handled at the
//!   Activity window by `HydrolysisHostView` via `Activity.setTranslucent` and
//!   `Window.setBackgroundBlurRadius` (honoring the system cross-window blur
//!   budget) combined with the level's source-over `Tint` clear colour.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use cherenkov_record::{BackdropId, BackdropSample, LayerId};

use super::HwuiError;
use super::buffer::CommandBuffer;
use super::effects::{EffectStage, emit_effect};
use super::geometry::narrow;
use super::ids::IdPool;
use super::lower::blur_radius;
use super::protocol::effect_kind;
use super::resources::{Dropped, Kind, SharedRegistry};

/// Parameters of a within-window `Material` backdrop group on the HWUI target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaterialBackdropSpec {
    /// Cubic Bézier control values `v0..v3` of the encoded-sRGB luma curve.
    pub curve: [f32; 4],
    /// How much of the tone curve replaces identity luma (`0..=1`).
    pub amount: f32,
    /// Chroma gain on `c - Y` (`saturation * (1 - amount)`).
    pub chroma: f32,
    /// Scalar offset added to every channel after the tone curve.
    pub offset: f32,
    /// Gaussian blur standard deviation in logical points.
    pub sigma_pt: f32,
    /// Capture resolution relative to device pixels (`0.25` for #1854).
    pub capture_scale: f32,
    /// Display density (device pixels per logical point) this group was built for.
    pub display_scale: f64,
    /// Nearest enclosing filtered frame layer (`None` for the surface root).
    pub canvas: Option<LayerId>,
    /// Anchor layer beneath which the group captures (`.material_group()`),
    /// or `None` for a solo group (captures beneath the member itself).
    pub anchor: Option<LayerId>,
}

impl MaterialBackdropSpec {
    /// Validates every numeric term before allocating any resource.
    fn validate(&self) -> Result<(), HwuiError> {
        let finite = self.curve.iter().all(|v| v.is_finite())
            && self.amount.is_finite()
            && self.chroma.is_finite()
            && self.offset.is_finite()
            && self.sigma_pt.is_finite()
            && self.capture_scale.is_finite()
            && self.display_scale.is_finite();
        if !finite {
            return Err(HwuiError::Unsupported {
                layer: 0,
                what: "material backdrop group carries a non-finite parameter".to_owned(),
            });
        }
        if self.sigma_pt < 0.0 || self.capture_scale <= 0.0 || self.display_scale <= 0.0 {
            return Err(HwuiError::Unsupported {
                layer: 0,
                what: format!(
                    "material backdrop group has invalid scale/sigma (sigma={}, capture_scale={}, display_scale={})",
                    self.sigma_pt, self.capture_scale, self.display_scale
                ),
            });
        }
        Ok(())
    }

    /// The two-stage `DefineEffect` payload at `density` device pixels per
    /// point: [`effect_kind::LUMA_CURVE`] followed by [`effect_kind::BLUR`]
    /// (colour-then-blur, matching water-rs/waterui#1854).
    #[must_use]
    pub(in crate::hwui) fn stages(&self, density: f64) -> [EffectStage; 2] {
        let mut luma = [0.0f32; 12];
        luma[0..4].copy_from_slice(&self.curve);
        luma[4] = self.amount;
        luma[5] = self.chroma;
        luma[6] = self.offset;

        let sigma_capture = f64::from(self.sigma_pt) * density * f64::from(self.capture_scale);
        let mut blur = [0.0f32; 12];
        blur[0] = narrow(blur_radius(sigma_capture));

        [
            EffectStage {
                kind: effect_kind::LUMA_CURVE,
                values: luma,
            },
            EffectStage {
                kind: effect_kind::BLUR,
                values: blur,
            },
        ]
    }
}

struct BackdropEntry {
    spec: MaterialBackdropSpec,
    effect_wire: u32,
    emitted_density_bits: u64,
}

struct BackdropStore {
    registry: SharedRegistry,
    ids: IdPool,
    /// Initial `DefineEffect` payloads not yet written; emitted even if the
    /// group drops before the frame so `ReleaseEffect` never names an
    /// undefined effect id.
    pending_effects: Vec<(u32, [EffectStage; 2])>,
    entries: BTreeMap<u32, BackdropEntry>,
    /// Wire ids whose handles dropped; the encoder releases their capture
    /// `RenderNode`s before recycling the ids.
    released: Vec<u32>,
}

/// Shared registry of live HWUI within-window `Material` backdrop groups,
/// held by both [`Encoder`](super::Encoder) and
/// [`HwuiResources`](super::HwuiResources).
#[derive(Clone)]
pub struct Backdrops(Rc<RefCell<BackdropStore>>);

impl std::fmt::Debug for Backdrops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backdrops").finish_non_exhaustive()
    }
}

/// A live within-window `Material` backdrop group registered on the HWUI
/// target. Dropping it queues the release of its capture `RenderNode` and
/// `RenderEffect` on the next encoded frame.
pub struct HwuiBackdropGroup {
    id: BackdropId,
    wire: u32,
    effect_wire: u32,
    spec: MaterialBackdropSpec,
    store: Rc<RefCell<BackdropStore>>,
    dropped: Dropped,
}

impl std::fmt::Debug for HwuiBackdropGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HwuiBackdropGroup")
            .field("id", &self.id)
            .field("effect_wire", &self.effect_wire)
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl HwuiBackdropGroup {
    /// The group's [`BackdropId`].
    #[must_use]
    pub const fn id(&self) -> BackdropId {
        self.id
    }

    /// A plain [`BackdropSample`] naming this group.
    #[must_use]
    pub const fn sample(&self) -> BackdropSample {
        BackdropSample::new(self.id)
    }

    /// The parameters this group was created with.
    #[must_use]
    pub const fn spec(&self) -> MaterialBackdropSpec {
        self.spec
    }
}

impl Drop for HwuiBackdropGroup {
    fn drop(&mut self) {
        let mut store = self.store.borrow_mut();
        store.entries.remove(&self.wire);
        store.released.push(self.wire);
        self.dropped.push(Kind::Effect, self.effect_wire);
    }
}

impl Backdrops {
    /// Creates an empty backdrop table sharing `registry`'s effect ids.
    pub(crate) fn new(registry: SharedRegistry) -> Self {
        Self(Rc::new(RefCell::new(BackdropStore {
            registry,
            ids: IdPool::new("backdrop"),
            pending_effects: Vec::new(),
            entries: BTreeMap::new(),
            released: Vec::new(),
        })))
    }

    /// Registers one within-window `Material` backdrop group and returns its
    /// owning handle.
    ///
    /// # Errors
    ///
    /// [`HwuiError::Unsupported`] on non-finite or non-positive parameters, or
    /// [`HwuiError::IdsExhausted`] when backdrop or effect ids are exhausted.
    pub(crate) fn register(
        &self,
        spec: MaterialBackdropSpec,
    ) -> Result<HwuiBackdropGroup, HwuiError> {
        spec.validate()?;
        let mut store = self.0.borrow_mut();
        let wire = store.ids.acquire()?;
        let acquired = store.registry.lock().acquire(Kind::Effect);
        let effect_wire = match acquired {
            Ok(id) => id,
            Err(error) => {
                store.ids.release(wire);
                return Err(error);
            }
        };
        let dropped = store.registry.dropped();
        let stages = spec.stages(spec.display_scale);
        store.pending_effects.push((effect_wire, stages));
        store.entries.insert(
            wire,
            BackdropEntry {
                spec,
                effect_wire,
                emitted_density_bits: spec.display_scale.to_bits(),
            },
        );
        Ok(HwuiBackdropGroup {
            id: BackdropId::new(u64::from(wire)),
            wire,
            effect_wire,
            spec,
            store: Rc::clone(&self.0),
            dropped,
        })
    }

    /// Emits queued initial `DefineEffect` definitions and updates any live
    /// group whose density moved since its last emission.
    pub(in crate::hwui) fn encode(
        &self,
        density: f64,
        buffer: &mut CommandBuffer,
    ) -> Result<(), HwuiError> {
        let mut store = self.0.borrow_mut();
        for (effect_wire, stages) in std::mem::take(&mut store.pending_effects) {
            emit_effect(buffer, effect_wire, &stages)?;
        }
        let bits = density.to_bits();
        for entry in store.entries.values_mut() {
            if entry.emitted_density_bits != bits {
                let stages = entry.spec.stages(density);
                emit_effect(buffer, entry.effect_wire, &stages)?;
                entry.emitted_density_bits = bits;
            }
        }
        Ok(())
    }

    /// Resolves a live backdrop group id to `(wire, spec, effect_wire)`.
    pub(in crate::hwui) fn resolve(
        &self,
        id: BackdropId,
        layer: u64,
    ) -> Result<(u32, MaterialBackdropSpec, u32), HwuiError> {
        let store = self.0.borrow();
        let wire = u32::try_from(id.raw()).ok();
        wire.and_then(|wire| {
            store
                .entries
                .get(&wire)
                .map(|entry| (wire, entry.spec, entry.effect_wire))
        })
        .ok_or_else(|| HwuiError::Unregistered {
            layer,
            kind: "backdrop",
            id: id.raw(),
        })
    }

    /// Recycles the wire ids of dropped backdrop groups after the encoder has
    /// released their capture nodes.
    pub(in crate::hwui) fn recycle_released(&self) {
        let mut store = self.0.borrow_mut();
        let released = std::mem::take(&mut store.released);
        for wire in released {
            store.ids.release(wire);
        }
    }
}
