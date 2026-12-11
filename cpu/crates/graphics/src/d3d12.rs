//! D3D12 command-token translation — the supported subset (WP3.4).
//!
//! Unlike D3D10/11, D3D12 work is modelled as *recorded command lists*:
//! draws/clears/barriers/descriptor-table bindings are recorded in order
//! into a [`CommandList`], `CloseList` seals it, and `ExecuteList`
//! applies its barriers against a [`ResourceStateTracker`] (atomically:
//! a list whose barriers do not match current resource states fails
//! without applying any of them) and validates its descriptor tables
//! against a generational [`DescriptorRegistry`]. The translated
//! [`D3DCommand`]s are still returned token-by-token so the device can
//! submit the frame; the list is the ordering/validation authority.
//!
//! Supported: Clear, indexed draws, Present (auto-closes + executes a
//! recording list), transition barriers, descriptor tables, pipeline
//! state as a bare material key.
//!
//! Explicitly unsupported (loud diagnostics, never silent): non-indexed
//! draws, bundles, root signatures, compute dispatch, copy queues /
//! `CopyResource`, raytracing (unknown token), split (begin/end-only)
//! and aliasing barriers.
//!
//! Token resource-state bits and barrier flags are NexArch wire values
//! (documented on [`ResourceState`] / [`barrier_flags`]), not header
//! constants. See [`crate::coverage`] (D3D12 table).

use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::d3d_common;
use crate::trace::{TraceEvent, TraceEventKind};

pub const OP_CLEAR: u32 = 0x0C01;
pub const OP_DRAW_INDEXED: u32 = 0x0C02;
pub const OP_PRESENT: u32 = 0x0C03;
pub const OP_SET_RENDER_TARGET: u32 = 0x0C04;
pub const OP_SET_TEXTURE: u32 = 0x0C05;
/// Recognised but unsupported (no CPU bundle replay).
pub const OP_EXECUTE_BUNDLE: u32 = 0x0C06;
/// Recognised but unsupported (CPU backend has no root-signature state).
pub const OP_SET_ROOT_SIGNATURE: u32 = 0x0C07;
/// Recognised but unsupported: non-indexed draws are not mapped in D3D12 mode.
pub const OP_DRAW_PRIMITIVE: u32 = 0x0C08;
/// Recognised but unsupported (no compute dispatch on the CPU device here).
pub const OP_DISPATCH: u32 = 0x0C09;
/// Transition barrier: `[raw_lo, raw_hi, before_bits, after_bits, subresource, flags]`.
pub const OP_BARRIER: u32 = 0x0C0A;
/// `SetDescriptorTable`: `[root_param, heap_type, base_index, count]`.
pub const OP_SET_DESCRIPTOR_TABLE: u32 = 0x0C0B;
/// Close the recording command list.
pub const OP_CLOSE_LIST: u32 = 0x0C0C;
/// Execute a closed list: `[list_id]`.
pub const OP_EXECUTE_LIST: u32 = 0x0C0D;
/// `SetPipelineState`: `[material_key]` (the only PSO field modelled).
pub const OP_SET_PIPELINE_STATE: u32 = 0x0C0E;
/// Recognised but unsupported: payload copies go through update_texture.
pub const OP_COPY_RESOURCE: u32 = 0x0C0F;

pub const CLEAR: u32 = OP_CLEAR;
pub const DRAW_INDEXED: u32 = OP_DRAW_INDEXED;
pub const PRESENT: u32 = OP_PRESENT;
pub const SET_RENDER_TARGET: u32 = OP_SET_RENDER_TARGET;
pub const SET_TEXTURE: u32 = OP_SET_TEXTURE;
pub const BARRIER: u32 = OP_BARRIER;
pub const SET_DESCRIPTOR_TABLE: u32 = OP_SET_DESCRIPTOR_TABLE;

/// `D3D12_ALL_SUBRESOURCES` wire value.
pub const ALL_SUBRESOURCES: u32 = u32::MAX;

/// Resource states (NexArch wire bits, one bit each).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceState {
    Common,
    RenderTarget,
    DepthWrite,
    DepthRead,
    NonPixelShaderResource,
    PixelShaderResource,
    UnorderedAccess,
    CopyDest,
    CopySource,
    ResolveDest,
    ResolveSource,
    Present,
    GenericRead,
    IndirectArgument,
}

impl ResourceState {
    #[must_use]
    pub const fn to_bits(self) -> u32 {
        match self {
            Self::Common => 1 << 0,
            Self::RenderTarget => 1 << 1,
            Self::DepthWrite => 1 << 2,
            Self::DepthRead => 1 << 3,
            Self::NonPixelShaderResource => 1 << 4,
            Self::PixelShaderResource => 1 << 5,
            Self::UnorderedAccess => 1 << 6,
            Self::CopyDest => 1 << 7,
            Self::CopySource => 1 << 8,
            Self::ResolveDest => 1 << 9,
            Self::ResolveSource => 1 << 10,
            Self::Present => 1 << 11,
            Self::GenericRead => 1 << 12,
            Self::IndirectArgument => 1 << 13,
        }
    }

    #[must_use]
    pub const fn from_bits(bits: u32) -> Option<Self> {
        match bits {
            0x0001 => Some(Self::Common),
            0x0002 => Some(Self::RenderTarget),
            0x0004 => Some(Self::DepthWrite),
            0x0008 => Some(Self::DepthRead),
            0x0010 => Some(Self::NonPixelShaderResource),
            0x0020 => Some(Self::PixelShaderResource),
            0x0040 => Some(Self::UnorderedAccess),
            0x0080 => Some(Self::CopyDest),
            0x0100 => Some(Self::CopySource),
            0x0200 => Some(Self::ResolveDest),
            0x0400 => Some(Self::ResolveSource),
            0x0800 => Some(Self::Present),
            0x1000 => Some(Self::GenericRead),
            0x2000 => Some(Self::IndirectArgument),
            _ => None,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Common => "Common",
            Self::RenderTarget => "RenderTarget",
            Self::DepthWrite => "DepthWrite",
            Self::DepthRead => "DepthRead",
            Self::NonPixelShaderResource => "NonPixelShaderResource",
            Self::PixelShaderResource => "PixelShaderResource",
            Self::UnorderedAccess => "UnorderedAccess",
            Self::CopyDest => "CopyDest",
            Self::CopySource => "CopySource",
            Self::ResolveDest => "ResolveDest",
            Self::ResolveSource => "ResolveSource",
            Self::Present => "Present",
            Self::GenericRead => "GenericRead",
            Self::IndirectArgument => "IndirectArgument",
        }
    }
}

/// Barrier flag bits (NexArch wire values).
pub mod barrier_flags {
    pub const UAV: u32 = 1 << 0;
    pub const ALIASING: u32 = 1 << 1;
    pub const BEGIN_ONLY: u32 = 1 << 2;
    pub const END_ONLY: u32 = 1 << 3;
    pub const KNOWN: u32 = UAV | ALIASING | BEGIN_ONLY | END_ONLY;
}

/// One D3D12 resource barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier {
    pub resource: u64,
    pub before: ResourceState,
    pub after: ResourceState,
    /// `ALL_SUBRESOURCES` for the whole resource.
    pub subresource: u32,
    pub flags: u32,
}

fn parse_barrier_words(args: &[u32]) -> Result<Barrier> {
    let raw = d3d_common::texture_words(
        d3d_common::word(args, 0, "barrier: missing resource low word")?,
        d3d_common::word(args, 1, "barrier: missing resource high word")?,
    )
    .ok_or(NexError::InvalidConfig(
        "barrier: resource handle must be a non-sentinel raw handle",
    ))?;
    let before_bits = d3d_common::word(args, 2, "barrier: missing before-state bits")?;
    let after_bits = d3d_common::word(args, 3, "barrier: missing after-state bits")?;
    let before = ResourceState::from_bits(before_bits).ok_or(NexError::InvalidConfig(
        "barrier: unknown before-state bits (exactly one state bit is required)",
    ))?;
    let after = ResourceState::from_bits(after_bits).ok_or(NexError::InvalidConfig(
        "barrier: unknown after-state bits (exactly one state bit is required)",
    ))?;
    let flags = d3d_common::word(args, 5, "barrier: missing flags word")?;
    if flags & !barrier_flags::KNOWN != 0 {
        return Err(NexError::InvalidConfig("barrier: unknown flag bits set"));
    }
    Ok(Barrier {
        resource: raw,
        before,
        after,
        subresource: d3d_common::word(args, 4, "barrier: missing subresource word")?,
        flags,
    })
}

/// Per-resource current-state tracker with atomic batch application.
#[derive(Clone, Debug, Default)]
pub struct ResourceStateTracker {
    entries: Vec<(u64, u32, ResourceState)>,
}

impl ResourceStateTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a resource's initial (whole-resource) state. Returns false
    /// when the resource is already registered.
    pub fn register(&mut self, raw: u64, initial: ResourceState) -> bool {
        if self.current(raw, ALL_SUBRESOURCES).is_some() {
            return false;
        }
        self.entries.push((raw, ALL_SUBRESOURCES, initial));
        true
    }

    /// Current state of a resource (exact subresource entry wins).
    #[must_use]
    pub fn current(&self, raw: u64, subresource: u32) -> Option<ResourceState> {
        if subresource != ALL_SUBRESOURCES {
            if let Some(state) = self
                .entries
                .iter()
                .find(|(r, s, _)| *r == raw && *s == subresource)
                .map(|(_, _, state)| *state)
            {
                return Some(state);
            }
        }
        self.entries
            .iter()
            .find(|(r, s, _)| *r == raw && *s == ALL_SUBRESOURCES)
            .map(|(_, _, state)| *state)
    }

    fn set(&mut self, raw: u64, subresource: u32, state: ResourceState) {
        if subresource == ALL_SUBRESOURCES {
            self.entries
                .retain(|(r, s, _)| !(*r == raw && *s != ALL_SUBRESOURCES));
            if let Some(slot) = self
                .entries
                .iter_mut()
                .find(|(r, s, _)| *r == raw && *s == ALL_SUBRESOURCES)
            {
                slot.2 = state;
                return;
            }
        }
        if let Some(slot) = self
            .entries
            .iter_mut()
            .find(|(r, s, _)| *r == raw && *s == subresource)
        {
            slot.2 = state;
        } else {
            self.entries.push((raw, subresource, state));
        }
    }

    /// Apply one barrier. UAV barriers (`before == after ==
    /// UnorderedAccess` with the UAV flag) are recorded no-ops; aliasing
    /// and split begin/end barriers are explicit unsupported diagnostics.
    pub fn transition(&mut self, barrier: Barrier) -> Result<()> {
        if barrier.flags & barrier_flags::ALIASING != 0 {
            return Err(NexError::Unsupported(
                "D3D12 aliasing barriers are not supported by the CPU backend",
            ));
        }
        if barrier.flags & (barrier_flags::BEGIN_ONLY | barrier_flags::END_ONLY) != 0 {
            return Err(NexError::Unsupported(
                "D3D12 split begin/end barriers are not supported; record a single transition barrier",
            ));
        }
        let is_uav = barrier.flags & barrier_flags::UAV != 0
            && barrier.before == ResourceState::UnorderedAccess
            && barrier.after == ResourceState::UnorderedAccess;
        if barrier.before == barrier.after && !is_uav {
            return Err(NexError::InvalidConfig(
                "barrier: before and after states are identical (not a UAV barrier)",
            ));
        }
        let current = self
            .current(barrier.resource, barrier.subresource)
            .ok_or_else(|| {
                NexError::Graphics(format!(
                    "barrier for unregistered resource {:#x}: register its initial state first",
                    barrier.resource
                ))
            })?;
        if current != barrier.before {
            return Err(NexError::Graphics(format!(
                "barrier state mismatch for resource {:#x} subresource {}: tracked as {}, barrier expects {}",
                barrier.resource,
                barrier.subresource,
                current.name(),
                barrier.before.name()
            )));
        }
        if !is_uav {
            self.set(barrier.resource, barrier.subresource, barrier.after);
        }
        Ok(())
    }

    /// Apply a batch atomically: barriers simulate in order on a clone and
    /// commit only when every one succeeds.
    pub fn transition_batch(&mut self, barriers: &[Barrier]) -> Result<()> {
        let mut sim = self.clone();
        for barrier in barriers {
            sim.transition(*barrier)?;
        }
        *self = sim;
        Ok(())
    }
}

/// Descriptor heap kinds modelled by the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DescriptorHeapType {
    CbvSrvUav,
    Sampler,
    Rtv,
    Dsv,
}

impl DescriptorHeapType {
    #[must_use]
    pub const fn from_token(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::CbvSrvUav),
            1 => Some(Self::Sampler),
            2 => Some(Self::Rtv),
            3 => Some(Self::Dsv),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CbvSrvUav => "CBV_SRV_UAV",
            Self::Sampler => "SAMPLER",
            Self::Rtv => "RTV",
            Self::Dsv => "DSV",
        }
    }

    const fn slot(self) -> usize {
        match self {
            Self::CbvSrvUav => 0,
            Self::Sampler => 1,
            Self::Rtv => 2,
            Self::Dsv => 3,
        }
    }
}

/// A generational descriptor handle: `(heap, index, generation)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DescriptorHandle {
    pub heap: DescriptorHeapType,
    pub index: u32,
    pub generation: u32,
}

impl DescriptorHandle {
    #[must_use]
    pub const fn new(heap: DescriptorHeapType, index: u32, generation: u32) -> Self {
        Self {
            heap,
            index,
            generation,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DescriptorSlot {
    raw: Option<u64>,
    generation: u32,
}

/// Generational descriptor registry: handles never alias after free
/// (the generation bumps, so a stale handle resolves to `None`).
#[derive(Clone, Debug)]
pub struct DescriptorRegistry {
    capacity: u32,
    heaps: [Vec<DescriptorSlot>; 4],
}

impl Default for DescriptorRegistry {
    fn default() -> Self {
        Self::new(256)
    }
}

impl DescriptorRegistry {
    #[must_use]
    pub fn new(capacity_per_heap: u32) -> Self {
        let heaps: [Vec<DescriptorSlot>; 4] = core::array::from_fn(|_| {
            vec![
                DescriptorSlot {
                    raw: None,
                    generation: 1,
                };
                capacity_per_heap as usize
            ]
        });
        Self {
            capacity: capacity_per_heap,
            heaps,
        }
    }

    #[must_use]
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    fn slot(&self, handle: DescriptorHandle) -> Result<DescriptorSlot> {
        let heap = &self.heaps[handle.heap.slot()];
        heap.get(handle.index as usize)
            .copied()
            .ok_or(NexError::InvalidConfig(
                "descriptor: index out of heap range",
            ))
            .and_then(|slot| {
                if slot.generation == handle.generation {
                    Ok(slot)
                } else {
                    Err(NexError::Graphics(
                        "descriptor: stale handle (generation mismatch after free)".to_owned(),
                    ))
                }
            })
    }

    /// Allocate the first free slot in `heap` for `raw`.
    pub fn alloc(&mut self, heap: DescriptorHeapType, raw: u64) -> Result<DescriptorHandle> {
        let slots = &mut self.heaps[heap.slot()];
        for (index, slot) in slots.iter_mut().enumerate() {
            if slot.raw.is_none() {
                slot.raw = Some(raw);
                #[allow(clippy::cast_possible_truncation)]
                return Ok(DescriptorHandle::new(heap, index as u32, slot.generation));
            }
        }
        Err(NexError::Graphics(format!(
            "descriptor heap {} is full (capacity {})",
            heap.name(),
            self.capacity
        )))
    }

    /// Write `raw` into an existing slot (descriptor-table bind path);
    /// returns the handle carrying the slot's current generation.
    pub fn write_slot(
        &mut self,
        heap: DescriptorHeapType,
        index: u32,
        raw: u64,
    ) -> Result<DescriptorHandle> {
        let slot =
            self.heaps[heap.slot()]
                .get_mut(index as usize)
                .ok_or(NexError::InvalidConfig(
                    "descriptor: index out of heap range",
                ))?;
        slot.raw = Some(raw);
        Ok(DescriptorHandle::new(heap, index, slot.generation))
    }

    /// Free a descriptor; its generation bumps so stale handles die.
    pub fn free(&mut self, handle: DescriptorHandle) -> Result<()> {
        let slot = self.slot(handle)?;
        if slot.raw.is_none() {
            return Err(NexError::Graphics(
                "descriptor: handle refers to an already-free slot".to_owned(),
            ));
        }
        let slot = &mut self.heaps[handle.heap.slot()][handle.index as usize];
        slot.raw = None;
        slot.generation = slot.generation.wrapping_add(1);
        if slot.generation == 0 {
            slot.generation = 1;
        }
        Ok(())
    }

    /// Resolve a handle to its raw resource, if live.
    #[must_use]
    pub fn resolve(&self, handle: DescriptorHandle) -> Option<u64> {
        self.slot(handle).ok().and_then(|slot| slot.raw)
    }

    /// Handle for `(heap, index)` with the slot's current generation.
    pub fn handle_at(&self, heap: DescriptorHeapType, index: u32) -> Result<DescriptorHandle> {
        let slot = self.slot(DescriptorHandle::new(
            heap,
            index,
            self.heaps[heap.slot()]
                .get(index as usize)
                .map(|s| s.generation)
                .ok_or(NexError::InvalidConfig(
                    "descriptor: index out of heap range",
                ))?,
        ))?;
        Ok(DescriptorHandle::new(heap, index, slot.generation))
    }

    /// Resolve a whole descriptor-table range to raw resources.
    pub fn resolve_table(
        &self,
        heap: DescriptorHeapType,
        base: u32,
        count: u32,
    ) -> Result<Vec<u64>> {
        let end = base.checked_add(count).ok_or(NexError::InvalidConfig(
            "descriptor table: base + count overflows",
        ))?;
        if end > self.capacity {
            return Err(NexError::Graphics(format!(
                "descriptor table {}[{}..{}] exceeds heap capacity {}",
                heap.name(),
                base,
                end,
                self.capacity
            )));
        }
        let mut out = Vec::with_capacity(count as usize);
        for index in base..end {
            let handle = self.handle_at(heap, index)?;
            match self.resolve(handle) {
                Some(raw) => out.push(raw),
                None => {
                    return Err(NexError::Graphics(format!(
                        "descriptor table {}[{}..{}] has an unallocated slot at index {}",
                        heap.name(),
                        base,
                        end,
                        index
                    )));
                }
            }
        }
        Ok(out)
    }
}

/// Lifecycle of a [`CommandList`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandListState {
    Recording,
    Closed,
    Executed,
}

impl CommandListState {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Closed => "Closed",
            Self::Executed => "Executed",
        }
    }
}

/// One recorded command-list operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordedOp {
    Clear {
        color_rgba: u32,
    },
    DrawIndexed {
        start_index: u32,
        index_count: u32,
        base_vertex: i32,
    },
    Barrier(Barrier),
    SetDescriptorTable {
        root_param: u32,
        heap: DescriptorHeapType,
        base: u32,
        count: u32,
    },
    SetPipelineState {
        material: u32,
    },
}

/// Summary of an executed command list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutionReport {
    pub list_id: u64,
    pub draws: u32,
    pub clears: u32,
    pub barriers_applied: u32,
    pub descriptor_tables: u32,
    pub ops: usize,
}

/// An ordered D3D12 command list: record → close → execute.
#[derive(Clone, Debug)]
pub struct CommandList {
    id: u64,
    state: CommandListState,
    ops: Vec<RecordedOp>,
}

impl CommandList {
    #[must_use]
    pub fn new(id: u64) -> Self {
        Self {
            id,
            state: CommandListState::Recording,
            ops: Vec::new(),
        }
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub const fn state(&self) -> CommandListState {
        self.state
    }

    #[must_use]
    pub fn ops(&self) -> &[RecordedOp] {
        &self.ops
    }

    /// Append an operation; recording into a non-recording list is an error.
    pub fn record(&mut self, op: RecordedOp) -> Result<()> {
        if self.state != CommandListState::Recording {
            return Err(NexError::InvalidConfig(
                "D3D12 command list: cannot record into a closed or executed list (open a new list)",
            ));
        }
        self.ops.push(op);
        Ok(())
    }

    pub fn record_clear(&mut self, color_rgba: u32) -> Result<()> {
        self.record(RecordedOp::Clear { color_rgba })
    }

    pub fn record_draw_indexed(
        &mut self,
        start_index: u32,
        index_count: u32,
        base_vertex: i32,
    ) -> Result<()> {
        self.record(RecordedOp::DrawIndexed {
            start_index,
            index_count,
            base_vertex,
        })
    }

    pub fn record_barrier(&mut self, barrier: Barrier) -> Result<()> {
        self.record(RecordedOp::Barrier(barrier))
    }

    /// Seal the list for execution.
    pub fn close(&mut self) -> Result<()> {
        if self.state != CommandListState::Recording {
            return Err(NexError::InvalidConfig(
                "D3D12 command list: close called on a list that is not recording",
            ));
        }
        self.state = CommandListState::Closed;
        Ok(())
    }

    /// Execute a closed list: barriers and descriptor tables are validated
    /// (barriers atomically, on a simulated tracker) before anything is
    /// committed, so a failing list leaves resource states untouched.
    pub fn execute(
        &mut self,
        tracker: &mut ResourceStateTracker,
        descriptors: &DescriptorRegistry,
    ) -> Result<ExecutionReport> {
        if self.state != CommandListState::Closed {
            return Err(NexError::InvalidConfig(
                "D3D12 command list: execute requires a closed list (record, then CloseList, then execute)",
            ));
        }
        let mut sim = tracker.clone();
        let mut report = ExecutionReport {
            list_id: self.id,
            ops: self.ops.len(),
            ..ExecutionReport::default()
        };
        for op in &self.ops {
            match op {
                RecordedOp::Clear { .. } => report.clears += 1,
                RecordedOp::DrawIndexed { .. } => report.draws += 1,
                RecordedOp::Barrier(barrier) => {
                    sim.transition(*barrier)?;
                    report.barriers_applied += 1;
                }
                RecordedOp::SetDescriptorTable {
                    heap, base, count, ..
                } => {
                    descriptors.resolve_table(*heap, *base, *count)?;
                    report.descriptor_tables += 1;
                }
                RecordedOp::SetPipelineState { .. } => {}
            }
        }
        *tracker = sim;
        self.state = CommandListState::Executed;
        Ok(report)
    }
}

/// Translate one D3D12 command token into an optional [`D3DCommand`].
/// Stateless counterpart of [`D3d12Translator::translate`]: barrier and
/// descriptor-table tokens are shape-validated here; ordering/state
/// validation needs the translator.
pub fn translate(op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
    match op {
        OP_CLEAR => d3d_common::clear(args).map(Some),
        OP_DRAW_INDEXED => d3d_common::draw(args, true).map(Some),
        OP_PRESENT => Ok(Some(D3DCommand::Present)),
        OP_SET_RENDER_TARGET => d3d_common::state_render_target(args).map(|()| None),
        OP_SET_TEXTURE => d3d_common::state_texture(args).map(|()| None),
        OP_BARRIER => {
            let barrier = parse_barrier_words(args)?;
            let is_uav = barrier.flags & barrier_flags::UAV != 0
                && barrier.before == ResourceState::UnorderedAccess
                && barrier.after == ResourceState::UnorderedAccess;
            if barrier.before == barrier.after && !is_uav {
                return Err(NexError::InvalidConfig(
                    "barrier: before and after states are identical (not a UAV barrier)",
                ));
            }
            Ok(Some(D3DCommand::ResourceBarrier {
                resource: barrier.resource,
                before: barrier.before.to_bits(),
                after: barrier.after.to_bits(),
                subresource: barrier.subresource,
                flags: barrier.flags,
            }))
        }
        OP_SET_DESCRIPTOR_TABLE => {
            d3d_common::word(args, 0, "descriptor table: missing root parameter")?;
            let heap_word = d3d_common::word(args, 1, "descriptor table: missing heap type")?;
            DescriptorHeapType::from_token(heap_word).ok_or(NexError::InvalidConfig(
                "descriptor table: unknown heap type",
            ))?;
            d3d_common::word(args, 2, "descriptor table: missing base index")?;
            let count = d3d_common::word(args, 3, "descriptor table: missing count")?;
            if count == 0 {
                return Err(NexError::InvalidConfig(
                    "descriptor table: count must be non-zero",
                ));
            }
            Ok(None)
        }
        OP_CLOSE_LIST => Ok(None),
        OP_EXECUTE_LIST => {
            d3d_common::word(args, 0, "execute list: missing list id")?;
            Ok(None)
        }
        OP_SET_PIPELINE_STATE => {
            d3d_common::word(args, 0, "pipeline state: missing material key")?;
            Ok(None)
        }
        OP_EXECUTE_BUNDLE => Err(NexError::Unsupported(
            "D3D12 ExecuteBundle is not supported by the CPU renderer",
        )),
        OP_SET_ROOT_SIGNATURE => Err(NexError::Unsupported(
            "D3D12 root signatures are not supported by the CPU renderer; bind descriptor tables directly",
        )),
        OP_DRAW_PRIMITIVE => Err(NexError::Unsupported(
            "D3D12 non-indexed draws are not supported; use OP_DRAW_INDEXED",
        )),
        OP_DISPATCH => Err(NexError::Unsupported(
            "D3D12 compute dispatch is not supported by the CPU renderer",
        )),
        OP_COPY_RESOURCE => Err(NexError::Unsupported(
            "D3D12 CopyResource is not supported by the CPU renderer; move texels with GraphicsDevice::update_texture",
        )),
        _ => Err(NexError::Unsupported("D3D12: unknown command token")),
    }
}

/// Stateful D3D12 translator: command-list recording/ordering, barrier
/// tracking and descriptor mapping (see module docs).
#[derive(Clone, Debug)]
pub struct D3d12Translator {
    tracker: ResourceStateTracker,
    descriptors: DescriptorRegistry,
    current_list: Option<CommandList>,
    completed_lists: Vec<CommandList>,
    next_list_id: u64,
    current_material: Option<u32>,
    render_target_count: u32,
    trace: Vec<TraceEvent>,
}

impl Default for D3d12Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d12Translator {
    #[must_use]
    pub fn new() -> Self {
        Self::with_descriptor_capacity(256)
    }

    #[must_use]
    pub fn with_descriptor_capacity(capacity_per_heap: u32) -> Self {
        Self {
            tracker: ResourceStateTracker::new(),
            descriptors: DescriptorRegistry::new(capacity_per_heap),
            current_list: None,
            completed_lists: Vec::new(),
            next_list_id: 1,
            current_material: None,
            render_target_count: 0,
            trace: Vec::new(),
        }
    }

    #[must_use]
    pub fn tracker(&self) -> &ResourceStateTracker {
        &self.tracker
    }

    #[must_use]
    pub fn descriptors(&self) -> &DescriptorRegistry {
        &self.descriptors
    }

    /// Translator-side trace events.
    #[must_use]
    pub fn trace(&self) -> &[TraceEvent] {
        &self.trace
    }

    pub fn clear_trace(&mut self) {
        self.trace.clear();
    }

    /// State of the in-flight list, if any.
    #[must_use]
    pub fn current_list_state(&self) -> Option<CommandListState> {
        self.current_list.as_ref().map(|list| list.state())
    }

    /// Lists that were closed and executed, in execution order.
    #[must_use]
    pub fn completed_lists(&self) -> &[CommandList] {
        &self.completed_lists
    }

    /// Register a resource's initial state for barrier validation.
    pub fn register_resource(&mut self, raw: u64, initial: ResourceState) -> bool {
        self.tracker.register(raw, initial)
    }

    /// Allocate a descriptor for `raw` in `heap`.
    pub fn descriptor_alloc(
        &mut self,
        heap: DescriptorHeapType,
        raw: u64,
    ) -> Result<DescriptorHandle> {
        let handle = self.descriptors.alloc(heap, raw)?;
        self.push_trace(
            TraceEventKind::Resource,
            format!(
                "descriptor alloc {}[{}] gen={} raw={raw:#x}",
                heap.name(),
                handle.index,
                handle.generation
            ),
        );
        Ok(handle)
    }

    /// Free a descriptor (its generation bumps; stale handles die).
    pub fn descriptor_free(&mut self, handle: DescriptorHandle) -> Result<()> {
        self.descriptors.free(handle)?;
        self.push_trace(
            TraceEventKind::Resource,
            format!(
                "descriptor free {}[{}] gen={}",
                handle.heap.name(),
                handle.index,
                handle.generation
            ),
        );
        Ok(())
    }

    fn push_trace(&mut self, kind: TraceEventKind, detail: String) {
        let seq = self.trace.len() as u64;
        self.trace.push(TraceEvent {
            seq,
            frame: 0,
            kind,
            detail,
        });
    }

    fn ensure_list(&mut self) -> &mut CommandList {
        if self.current_list.is_none() {
            let id = self.next_list_id;
            self.next_list_id = self.next_list_id.wrapping_add(1).max(1);
            self.current_list = Some(CommandList::new(id));
        }
        self.current_list.as_mut().expect("list ensured above")
    }

    fn finish_current_list(&mut self) -> Result<ExecutionReport> {
        let mut list = self.current_list.take().ok_or(NexError::InvalidConfig(
            "D3D12: no command list to execute (record work first)",
        ))?;
        let report = list.execute(&mut self.tracker, &self.descriptors);
        match report {
            Ok(report) => {
                self.push_trace(
                    TraceEventKind::StateChange,
                    format!(
                        "execute list {} draws={} clears={} barriers={} descriptor_tables={}",
                        report.list_id,
                        report.draws,
                        report.clears,
                        report.barriers_applied,
                        report.descriptor_tables
                    ),
                );
                self.completed_lists.push(list);
                Ok(report)
            }
            Err(error) => {
                // Keep the failed list inspectable as closed-but-not-executed.
                self.current_list = Some(list);
                Err(error)
            }
        }
    }

    /// Translate one token against the current recording state.
    pub fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        match op {
            OP_CLEAR => {
                let command = d3d_common::clear(args)?;
                let color = match &command {
                    D3DCommand::Clear { color } => *color,
                    _ => unreachable!("clear decode"),
                };
                self.ensure_list().record_clear(color.to_u32())?;
                Ok(Some(command))
            }
            OP_DRAW_INDEXED => {
                let mut command = d3d_common::draw(args, true)?;
                let (index_count, material_slot) = match &mut command {
                    D3DCommand::DrawTriangles {
                        indices, material, ..
                    } => (indices.len() as u32, material),
                    _ => {
                        return Err(NexError::InvalidConfig(
                            "D3D12 draw: internal decode mismatch",
                        ));
                    }
                };
                if let Some(material) = self.current_material {
                    *material_slot = material;
                }
                self.ensure_list().record_draw_indexed(0, index_count, 0)?;
                Ok(Some(command))
            }
            OP_PRESENT => {
                // Presenting flushes the recording pipeline: close + execute
                // any pending list (applying its barriers) first.
                if let Some(list) = &self.current_list {
                    if list.state() == CommandListState::Recording {
                        // Clone-free close: borrow through the field.
                        self.current_list
                            .as_mut()
                            .expect("list present checked above")
                            .close()?;
                    }
                    self.finish_current_list()?;
                }
                Ok(Some(D3DCommand::Present))
            }
            OP_SET_RENDER_TARGET => {
                let count =
                    d3d_common::word(args, 0, "D3D12 set-render-target: missing count word")?;
                if count == 0 || count > 8 {
                    return Err(NexError::InvalidConfig(
                        "D3D12 set-render-target: count must be in 1..=8",
                    ));
                }
                self.render_target_count = count;
                self.push_trace(
                    TraceEventKind::StateChange,
                    format!("d3d12 render-target count {count}"),
                );
                Ok(None)
            }
            OP_SET_TEXTURE => {
                d3d_common::state_texture(args)?;
                self.push_trace(
                    TraceEventKind::Resource,
                    "d3d12 legacy set-texture token accepted as no-op (use descriptor tables)"
                        .to_owned(),
                );
                Ok(None)
            }
            OP_BARRIER => {
                let barrier = parse_barrier_words(args)?;
                let is_uav = barrier.flags & barrier_flags::UAV != 0
                    && barrier.before == ResourceState::UnorderedAccess
                    && barrier.after == ResourceState::UnorderedAccess;
                if barrier.before == barrier.after && !is_uav {
                    return Err(NexError::InvalidConfig(
                        "barrier: before and after states are identical (not a UAV barrier)",
                    ));
                }
                self.ensure_list().record_barrier(barrier)?;
                Ok(Some(D3DCommand::ResourceBarrier {
                    resource: barrier.resource,
                    before: barrier.before.to_bits(),
                    after: barrier.after.to_bits(),
                    subresource: barrier.subresource,
                    flags: barrier.flags,
                }))
            }
            OP_SET_DESCRIPTOR_TABLE => {
                let root_param =
                    d3d_common::word(args, 0, "descriptor table: missing root parameter")?;
                let heap_word = d3d_common::word(args, 1, "descriptor table: missing heap type")?;
                let heap = DescriptorHeapType::from_token(heap_word).ok_or(
                    NexError::InvalidConfig("descriptor table: unknown heap type"),
                )?;
                let base = d3d_common::word(args, 2, "descriptor table: missing base index")?;
                let count = d3d_common::word(args, 3, "descriptor table: missing count")?;
                if count == 0 {
                    return Err(NexError::InvalidConfig(
                        "descriptor table: count must be non-zero",
                    ));
                }
                let resolved = self.descriptors.resolve_table(heap, base, count)?;
                self.ensure_list().record(RecordedOp::SetDescriptorTable {
                    root_param,
                    heap,
                    base,
                    count,
                })?;
                self.push_trace(
                    TraceEventKind::Resource,
                    format!(
                        "descriptor table root={root_param} {}[{}..{}] -> {:?}",
                        heap.name(),
                        base,
                        base + count,
                        resolved
                    ),
                );
                Ok(Some(D3DCommand::SetDescriptor {
                    heap: heap_word,
                    index: base,
                    raw: resolved.first().copied().unwrap_or(0),
                }))
            }
            OP_CLOSE_LIST => {
                let list = self.current_list.as_mut().ok_or(NexError::InvalidConfig(
                    "D3D12 CloseList: no command list is recording",
                ))?;
                list.close()?;
                let id = list.id();
                self.push_trace(TraceEventKind::StateChange, format!("close list {id}"));
                Ok(None)
            }
            OP_EXECUTE_LIST => {
                let id = d3d_common::word(args, 0, "execute list: missing list id")? as u64;
                let list = self.current_list.as_ref().ok_or(NexError::InvalidConfig(
                    "D3D12 ExecuteList: no command list exists",
                ))?;
                if list.id() != id {
                    return Err(NexError::Graphics(format!(
                        "D3D12 ExecuteList: list id {id} does not match the current list {}",
                        list.id()
                    )));
                }
                self.finish_current_list()?;
                Ok(None)
            }
            OP_SET_PIPELINE_STATE => {
                let material = d3d_common::word(args, 0, "pipeline state: missing material key")?;
                self.current_material = Some(material);
                self.ensure_list()
                    .record(RecordedOp::SetPipelineState { material })?;
                self.push_trace(
                    TraceEventKind::Shader,
                    format!("d3d12 pipeline state material {material:#010x}"),
                );
                Ok(None)
            }
            _ => translate(op, args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Rgba8;

    fn barrier(raw: u64, before: ResourceState, after: ResourceState) -> Barrier {
        Barrier {
            resource: raw,
            before,
            after,
            subresource: ALL_SUBRESOURCES,
            flags: 0,
        }
    }

    #[test]
    fn supported_subset() {
        assert_eq!(
            translate(OP_CLEAR, &[Rgba8::GREEN.to_u32()]).unwrap(),
            Some(D3DCommand::Clear {
                color: Rgba8::GREEN
            })
        );
        assert_eq!(
            translate(OP_PRESENT, &[]).unwrap(),
            Some(D3DCommand::Present)
        );
        assert_eq!(translate(OP_SET_TEXTURE, &[0, 0]).unwrap(), None);
        assert_eq!(translate(OP_SET_RENDER_TARGET, &[0]).unwrap(), None);
        let mut args = vec![3u32, 0, 0, 0, 3];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        args.extend([0, 1, 2]);
        assert!(matches!(
            translate(OP_DRAW_INDEXED, &args).unwrap(),
            Some(D3DCommand::DrawTriangles { .. })
        ));
    }

    #[test]
    fn narrow_subset_returns_clear_errors() {
        for op in [
            OP_DRAW_PRIMITIVE,
            OP_EXECUTE_BUNDLE,
            OP_SET_ROOT_SIGNATURE,
            OP_DISPATCH,
            OP_COPY_RESOURCE,
            0xFFFF_FFFF,
        ] {
            assert!(
                matches!(translate(op, &[]), Err(NexError::Unsupported(_))),
                "op {op:#x}"
            );
        }
    }

    #[test]
    fn tracker_transitions_and_atomic_batches() {
        let mut tracker = ResourceStateTracker::new();
        assert!(tracker.register(9, ResourceState::Common));
        assert!(!tracker.register(9, ResourceState::RenderTarget));
        assert_eq!(
            tracker.current(9, ALL_SUBRESOURCES),
            Some(ResourceState::Common)
        );
        tracker
            .transition(barrier(
                9,
                ResourceState::Common,
                ResourceState::RenderTarget,
            ))
            .unwrap();
        // Wrong before-state is a loud mismatch.
        assert!(
            tracker
                .transition(barrier(9, ResourceState::Common, ResourceState::Present))
                .is_err()
        );
        // Atomic batch: first barrier valid, second invalid -> nothing applies.
        let batch = [
            barrier(
                9,
                ResourceState::RenderTarget,
                ResourceState::PixelShaderResource,
            ),
            barrier(9, ResourceState::Common, ResourceState::Present),
        ];
        assert!(tracker.transition_batch(&batch).is_err());
        assert_eq!(
            tracker.current(9, ALL_SUBRESOURCES),
            Some(ResourceState::RenderTarget)
        );
        tracker.transition_batch(&batch[..1]).unwrap();
        assert_eq!(
            tracker.current(9, 0),
            Some(ResourceState::PixelShaderResource)
        );
        // Unregistered resource.
        assert!(
            tracker
                .transition(barrier(77, ResourceState::Common, ResourceState::Present))
                .is_err()
        );
        // UAV no-op barrier.
        let uav = Barrier {
            resource: 9,
            before: ResourceState::UnorderedAccess,
            after: ResourceState::UnorderedAccess,
            subresource: ALL_SUBRESOURCES,
            flags: barrier_flags::UAV,
        };
        // Tracked state is PixelShaderResource, so even UAV form mismatches.
        assert!(tracker.transition(uav).is_err());
    }

    #[test]
    fn descriptor_generations_prevent_stale_aliasing() {
        let mut registry = DescriptorRegistry::new(4);
        let first = registry.alloc(DescriptorHeapType::CbvSrvUav, 100).unwrap();
        let second = registry.alloc(DescriptorHeapType::CbvSrvUav, 200).unwrap();
        assert_eq!((first.index, second.index), (0, 1));
        assert_eq!(registry.resolve(first), Some(100));
        registry.free(first).unwrap();
        assert_eq!(registry.resolve(first), None, "stale handle must die");
        let third = registry.alloc(DescriptorHeapType::CbvSrvUav, 300).unwrap();
        assert_eq!(third.index, first.index, "slot reused");
        assert!(third.generation > first.generation);
        assert_eq!(registry.resolve(third), Some(300));
        assert_eq!(registry.resolve(first), None, "old generation still dead");
        let table = registry
            .resolve_table(DescriptorHeapType::CbvSrvUav, 0, 2)
            .unwrap();
        assert_eq!(table, vec![300, 200]);
        assert!(
            registry
                .resolve_table(DescriptorHeapType::CbvSrvUav, 3, 2)
                .is_err()
        );
    }

    #[test]
    fn command_list_ordering_is_enforced() {
        let mut tracker = ResourceStateTracker::new();
        tracker.register(9, ResourceState::Common);
        let descriptors = DescriptorRegistry::new(4);
        let mut list = CommandList::new(1);
        list.record_barrier(barrier(
            9,
            ResourceState::Common,
            ResourceState::RenderTarget,
        ))
        .unwrap();
        assert!(
            list.execute(&mut tracker, &descriptors).is_err(),
            "open list"
        );
        list.close().unwrap();
        assert!(
            list.record_barrier(barrier(
                9,
                ResourceState::RenderTarget,
                ResourceState::Present,
            ))
            .is_err()
        );
        let report = list.execute(&mut tracker, &descriptors).unwrap();
        assert_eq!(report.barriers_applied, 1);
        assert_eq!(
            tracker.current(9, ALL_SUBRESOURCES),
            Some(ResourceState::RenderTarget)
        );
        assert!(
            list.execute(&mut tracker, &descriptors).is_err(),
            "double execute"
        );
        assert!(list.close().is_err());
    }

    #[test]
    fn translator_minimal_sequence_and_ordering_errors() {
        let mut tr = D3d12Translator::new();
        tr.register_resource(9, ResourceState::Common);
        let handle = tr
            .descriptor_alloc(DescriptorHeapType::CbvSrvUav, 55)
            .unwrap();
        assert_eq!(handle.index, 0);
        // Common -> RenderTarget, draw, -> Present, close, execute, present.
        let to_rt = [
            9u32,
            0,
            ResourceState::Common.to_bits(),
            ResourceState::RenderTarget.to_bits(),
            ALL_SUBRESOURCES,
            0,
        ];
        assert!(matches!(
            tr.translate(OP_BARRIER, &to_rt).unwrap(),
            Some(D3DCommand::ResourceBarrier { .. })
        ));
        let mut args = vec![3u32, 0, 0, 0, 3];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        args.extend([0, 1, 2]);
        assert!(matches!(
            tr.translate(OP_DRAW_INDEXED, &args).unwrap(),
            Some(D3DCommand::DrawTriangles { .. })
        ));
        let to_present = [
            9u32,
            0,
            ResourceState::RenderTarget.to_bits(),
            ResourceState::Present.to_bits(),
            ALL_SUBRESOURCES,
            0,
        ];
        tr.translate(OP_BARRIER, &to_present).unwrap();
        tr.translate(OP_CLOSE_LIST, &[]).unwrap();
        // Executing applies both barriers in order.
        tr.translate(OP_EXECUTE_LIST, &[1]).unwrap();
        assert_eq!(
            tr.tracker().current(9, ALL_SUBRESOURCES),
            Some(ResourceState::Present)
        );
        assert_eq!(tr.completed_lists().len(), 1);
        assert_eq!(
            tr.translate(OP_PRESENT, &[]).unwrap(),
            Some(D3DCommand::Present)
        );

        // Wrong-order barrier fails at execute time, leaving state untouched.
        let mut tr = D3d12Translator::new();
        tr.register_resource(9, ResourceState::Common);
        let wrong = [
            9u32,
            0,
            ResourceState::RenderTarget.to_bits(),
            ResourceState::Present.to_bits(),
            ALL_SUBRESOURCES,
            0,
        ];
        tr.translate(OP_BARRIER, &wrong).unwrap();
        tr.translate(OP_CLOSE_LIST, &[]).unwrap();
        assert!(tr.translate(OP_EXECUTE_LIST, &[1]).is_err());
        assert_eq!(
            tr.tracker().current(9, ALL_SUBRESOURCES),
            Some(ResourceState::Common)
        );
        // Recording after close is an error.
        assert!(tr.translate(OP_BARRIER, &wrong).is_err());
    }

    #[test]
    fn free_barrier_token_parses_states() {
        let words = [
            9u32,
            0,
            ResourceState::Common.to_bits(),
            ResourceState::RenderTarget.to_bits(),
            ALL_SUBRESOURCES,
            0,
        ];
        let cmd = translate(OP_BARRIER, &words).unwrap().expect("barrier cmd");
        assert_eq!(
            cmd,
            D3DCommand::ResourceBarrier {
                resource: 9,
                before: ResourceState::Common.to_bits(),
                after: ResourceState::RenderTarget.to_bits(),
                subresource: ALL_SUBRESOURCES,
                flags: 0,
            }
        );
        let same = [9u32, 0, 1, 1, ALL_SUBRESOURCES, 0];
        assert!(translate(OP_BARRIER, &same).is_err());
        let bad_bits = [9u32, 0, 3, 2, ALL_SUBRESOURCES, 0];
        assert!(translate(OP_BARRIER, &bad_bits).is_err());
    }
}
