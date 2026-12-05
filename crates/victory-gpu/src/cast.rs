//! Host textures read in another format than they are written in, as they
//! are: made with that format among their castable ones
//! (`RelaxedFormatCastingSupported`), so a view in it reads the texture's
//! memory with no copy.
//!
//! The title packs light as R9G9B9E5 into R32_UINT textures with compute
//! shaders (which cannot write R9G9B9E5) and samples it through R9G9B9E5
//! views placed at the same memory (`crate::resource::alias_of`): the sky,
//! the sky and light probes, the bounced light. On the host those are two
//! textures, and the R9G9B9E5 one was brought up to date with a copy from
//! the other at the first read of every list (`crate::texture::alias`):
//! 57 to 81 copies a frame. The driver records a copy between those two
//! formats under a lock of its own that it holds while it waits for the
//! card, and every other list thread waited for it: 16 % of their time in
//! a profile of the house, 20 % with the copies themselves.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{GUID, Interface};

/// Marks a host texture made with castable formats (private data on it).
const MARK: GUID = GUID::from_u128(0x6f1d_2a64_8c3e_4b0a_9d57_c2e1_a0f4_3b19);

/// The formats besides its own a host texture of `format` with `flags`
/// (the host's) is made castable to: R9G9B9E5 for a 32-bit integer texture
/// shaders write (the title's packed light). None for any other.
pub(crate) fn formats(format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> &'static [DXGI_FORMAT] {
    const PACKED: [DXGI_FORMAT; 1] = [DXGI_FORMAT_R9G9B9E5_SHAREDEXP];
    let words = format == DXGI_FORMAT_R32_UINT || format == DXGI_FORMAT_R32_SINT;
    if words && (flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) != 0 {
        &PACKED
    } else {
        &[]
    }
}

/// Whether host textures are made castable and placed views read through
/// them: the card casts formats so (`RelaxedFormatCastingSupported`), and
/// not `VICTORY_CAST_PACKED=0` (the copies as before). Asked once the host
/// device is made.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_CAST_PACKED").is_none_or(|v| v != "0");
        let on = asked && crate::resource::casting_support().1;
        tracing::info!(on, asked, "packed light read through castable textures (VICTORY_CAST_PACKED)");
        on
    })
}

/// Since the start: host textures made castable, and table reads of placed
/// views served by one with no copy.
pub(crate) static COUNTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A placed view's texture read through the castable texture the host
/// writes in its memory ([`bound`]), which this holds alive.
pub(crate) struct Bound {
    held: crate::resource::Held,
    pub(crate) copy: std::sync::Arc<crate::resource::HostTexture>,
}

impl Bound {
    /// The title texture the view reads.
    pub(crate) fn source(&self) -> crate::object::This {
        self.held.get()
    }
}

/// What [`bound`] last found for each placed texture: the source and the
/// serial of its host copy.
static BOUND: std::sync::Mutex<Option<std::collections::HashMap<usize, (usize, u64)>>> = std::sync::Mutex::new(None);
/// Changed whenever [`bound`] finds otherwise for a placed texture than it
/// did before ([`generation`]).
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Goes up whenever what a placed texture is read through changes. Slots
/// made before name the old texture: whatever keeps made slots for reuse
/// (a draw's tables, a list's views) keys them with this too, so none made
/// under one answer is used under another.
pub(crate) fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// For `placed`, a texture made for an R9G9B9E5 view the title placed in
/// memory: the texture the host writes there (`crate::resource::alias_of`)
/// if its host copy was made castable to R9G9B9E5 ([`committed`]) and is
/// whole (not made from a later level, not in tiles). A slot for such a
/// view is made on that copy and the read brings that copy to the shader
/// read state; the placed texture's own copy is not used or brought up to
/// date. Only for a draw's own table slots ([`in_table`]): the title's
/// slots that shaders pick by index go on as before.
pub(crate) fn bound(placed: crate::object::This) -> Option<Bound> {
    use std::sync::atomic::Ordering::{AcqRel, Relaxed};
    if !on() || !crate::resource::packed_texture(placed) {
        return None;
    }
    let found = crate::resource::alias_of(placed).and_then(|held| {
        let copy = crate::resource::host_copy(held.get())?;
        if !copy.casts() {
            refused(placed, held.get(), &copy);
            return None;
        }
        Some(Bound { held, copy })
    });
    let now = found.as_ref().map(|b| (b.source() as usize, b.copy.serial));
    {
        let mut map = BOUND.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(Default::default);
        let was = map.get(&(placed as usize)).copied();
        if was != now {
            match now {
                Some(now) => map.insert(placed as usize, now),
                None => map.remove(&(placed as usize)),
            };
            // (Under the lock: no slot is made under the new answer before
            // the generation says it changed.)
            let n = GENERATION.fetch_add(1, AcqRel) + 1;
            if n <= 256 || n.is_power_of_two() {
                tracing::info!(view = ?placed, ?was, ?now, times = n, "a placed R9G9B9E5 view's texture is read through (source, host serial)");
            }
        }
    }
    if found.is_some() {
        COUNTS[1].fetch_add(1, Relaxed);
    }
    found
}

/// Says once for each placed texture why the texture the host writes in
/// its memory is not read as it is (its copy is still made for each list).
#[cold]
fn refused(placed: crate::object::This, source: crate::object::This, copy: &crate::resource::HostTexture) {
    static SAID: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() >= 64 || said.contains(&(placed as usize)) {
        return;
    }
    said.push(placed as usize);
    // SAFETY: a live texture.
    let desc = unsafe { copy.texture.GetDesc() };
    tracing::info!(
        view = ?placed,
        ?source,
        format = desc.Format.0,
        flags = format_args!("{:#x}", desc.Flags.0),
        width = desc.Width,
        height = desc.Height,
        levels = desc.MipLevels,
        layers = desc.DepthOrArraySize,
        made_castable = marked(&copy.texture),
        base = copy.base,
        tiled = copy.tiled.is_some(),
        "a placed R9G9B9E5 view's texture is copied: the texture the host writes there is not castable"
    );
}

thread_local! {
    static TABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, slots made and reads brought up to date on this thread
/// are a draw's own table's (`on`) or not; as before once dropped.
pub(crate) struct Scope(bool);

pub(crate) fn scope(on: bool) -> Scope {
    Scope(TABLE.replace(on))
}

impl Drop for Scope {
    fn drop(&mut self) {
        TABLE.set(self.0);
    }
}

/// Whether this thread makes a draw's own table ([`scope`]).
pub(crate) fn in_table() -> bool {
    TABLE.get()
}

/// A committed texture like `CreateCommittedResource` makes, castable to
/// `formats` and marked so ([`marked`]), in the common state: it is made
/// with a barrier layout, and the host's legacy barriers may move a texture
/// so made only from the common layout (the debug layer refuses the first
/// barrier from any other, id 1350), so its state is tracked from
/// `D3D12_RESOURCE_STATE_COMMON` whatever the title asked for. `None` when
/// it cannot be made so (no `ID3D12Device10`, no formats): the caller makes
/// it as before. The error of the creation otherwise.
///
/// # Safety
/// `desc` describes a texture, `clear` (if any) points to a clear value.
pub(crate) unsafe fn committed(
    device: &ID3D12Device,
    heap: &D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    desc: &D3D12_RESOURCE_DESC,
    clear: Option<*const D3D12_CLEAR_VALUE>,
    formats: &[DXGI_FORMAT],
) -> Option<windows::core::Result<ID3D12Resource>> {
    if formats.is_empty() {
        return None;
    }
    let layout = D3D12_BARRIER_LAYOUT_COMMON;
    let device = device.cast::<ID3D12Device10>().ok()?;
    let desc1 = D3D12_RESOURCE_DESC1 {
        Dimension: desc.Dimension,
        Alignment: desc.Alignment,
        Width: desc.Width,
        Height: desc.Height,
        DepthOrArraySize: desc.DepthOrArraySize,
        MipLevels: desc.MipLevels,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Layout: desc.Layout,
        Flags: desc.Flags,
        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: as the caller promises; the out pointer is ours.
    let result = unsafe {
        device.CreateCommittedResource3(
            heap,
            heap_flags,
            &desc1,
            layout,
            clear,
            None::<&ID3D12ProtectedResourceSession>,
            Some(formats),
            &mut made,
        )
    };
    Some(result.and_then(|()| {
        let made = made.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let yes = 1u8;
        // SAFETY: one byte of ours, copied by the runtime.
        unsafe { made.SetPrivateData(&MARK, 1, Some(std::ptr::from_ref(&yes).cast())) }?;
        COUNTS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(made)
    }))
}

/// Whether `resource` was made by [`committed`].
pub(crate) fn marked(resource: &ID3D12Resource) -> bool {
    let mut value = 0u8;
    let mut size = 1u32;
    // SAFETY: a one-byte buffer of ours and its size.
    unsafe { resource.GetPrivateData(&MARK, &mut size, Some(std::ptr::from_mut(&mut value).cast())) }.is_ok()
        && value == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only 32-bit integer textures shaders write are made castable, and
    /// only to R9G9B9E5.
    #[test]
    fn only_written_words_are_made_castable() {
        let uav = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        assert_eq!(formats(DXGI_FORMAT_R32_UINT, uav), &[DXGI_FORMAT_R9G9B9E5_SHAREDEXP]);
        assert_eq!(formats(DXGI_FORMAT_R32_SINT, uav | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), &[DXGI_FORMAT_R9G9B9E5_SHAREDEXP]);
        assert!(formats(DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_NONE).is_empty());
        assert!(formats(DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET).is_empty());
        assert!(formats(DXGI_FORMAT_R32_FLOAT, uav).is_empty());
        assert!(formats(DXGI_FORMAT_R11G11B10_FLOAT, uav).is_empty());
        assert!(formats(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, uav).is_empty());
    }

    /// A draw's own table is told apart on its thread alone, nested scopes
    /// give back what they found.
    #[test]
    fn table_scopes_nest_and_stay_on_their_thread() {
        assert!(!in_table());
        {
            let _own = scope(true);
            assert!(in_table());
            assert!(!std::thread::spawn(in_table).join().unwrap());
            {
                let _title = scope(false);
                assert!(!in_table());
            }
            assert!(in_table());
        }
        assert!(!in_table());
    }
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
    use windows::core::s;

    /// R9G9B9E5 as the format defines it: 9-bit mantissas without a hidden
    /// bit, a shared exponent biased by 15.
    fn decode(word: u32) -> [f32; 3] {
        let e = (word >> 27) as i32 - 15 - 9;
        let m = |shift: u32| ((word >> shift) & 0x1ff) as f32 * (2f32).powi(e);
        [m(0), m(9), m(18)]
    }

    /// The word the writing shader stores at a texel (as `word` there).
    fn word(x: u32, y: u32, z: u32, mip: u32, seed: u32) -> u32 {
        const EDGES: [u32; 6] = [0, 0x07ff_ffff, 0xffff_ffff, 0x7800_0100, 1, 0xf800_0000];
        if x == 0 && y == 0 {
            return EDGES[z as usize % 6];
        }
        let mut h = x.wrapping_mul(73_856_093)
            ^ y.wrapping_mul(19_349_663)
            ^ z.wrapping_mul(83_492_791)
            ^ (mip + 7 * seed).wrapping_mul(2_654_435_761);
        h ^= h >> 13;
        h = h.wrapping_mul(0x5bd1_e995);
        h ^ (h >> 15)
    }

    const SHADER: &[u8] = br#"
#define RW "RootConstants(num32BitConstants=4, b0), DescriptorTable(UAV(u0))"
#define RR "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0)), UAV(u1)"
cbuffer C : register(b0) { uint mip; uint size; uint base; uint seed; };
RWTexture2DArray<uint> dst : register(u0);
Texture2DArray<float4> src : register(t0);
RWStructuredBuffer<float4> outb : register(u1);
static const uint EDGES[6] = { 0u, 0x07ffffffu, 0xffffffffu, 0x78000100u, 1u, 0xf8000000u };
uint word(uint3 id) {
    if (id.x == 0 && id.y == 0) return EDGES[id.z % 6];
    uint h = (id.x * 73856093u) ^ (id.y * 19349663u) ^ (id.z * 83492791u) ^ ((mip + 7u * seed) * 2654435761u);
    h ^= h >> 13;
    h *= 0x5bd1e995u;
    return h ^ (h >> 15);
}
[RootSignature(RW)] [numthreads(4, 4, 1)]
void w(uint3 id : SV_DispatchThreadID) { if (id.x < size && id.y < size) dst[id] = word(id); }
[RootSignature(RR)] [numthreads(4, 4, 1)]
void r(uint3 id : SV_DispatchThreadID) {
    if (id.x < size && id.y < size) outb[base + (id.z * size + id.y) * size + id.x] = src.Load(int4(id.xyz, mip));
}
"#;

    /// The stored messages of error severity (or worse).
    fn errors(q: &ID3D12InfoQueue) -> Vec<String> {
        let mut bad = Vec::new();
        // SAFETY: reads stored messages into buffers sized by `GetMessage`.
        unsafe {
            for i in 0..q.GetNumStoredMessages() {
                let mut size = 0;
                if q.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buf = vec![0u64; size.div_ceil(8)];
                let m = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if q.GetMessage(i, Some(m), &mut size).is_ok() && (*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                    let text = std::slice::from_raw_parts((*m).pDescription, (*m).DescriptionByteLength);
                    bad.push(format!(
                        "id={} sev={}: {}",
                        (*m).ID.0,
                        (*m).Severity.0,
                        String::from_utf8_lossy(text).trim_end_matches('\0')
                    ));
                }
            }
            q.ClearStoredMessages();
        }
        bad
    }

    /// An R32_UINT texture with unordered access made by [`committed`]
    /// (castable to R9G9B9E5), written by a compute shader through R32_UINT
    /// views and read through one R9G9B9E5 view of all its levels and
    /// layers, with legacy barriers as the host records them from the
    /// common state on, three times (written again after it was read, in
    /// lists of their own): every texel reads as the format decodes the
    /// word, with the debug layer and GPU-based validation reporting
    /// nothing. Run alone (the debug layer removes devices made before it):
    /// `cargo test --release -p victory-gpu --lib cast::tests -- --ignored`.
    #[test]
    #[ignore = "a D3D12 device with the debug layer: run alone"]
    fn packed_light_reads_through_a_cast_view() {
        const SIZE: u32 = 8;
        const MIPS: u32 = 3;
        const LAYERS: u32 = 6;
        let texels: u32 = (0..MIPS).map(|m| (SIZE >> m) * (SIZE >> m) * LAYERS).sum();
        // SAFETY: the debug layer before any device of this process.
        unsafe {
            let mut debug: Option<ID3D12Debug> = None;
            D3D12GetDebugInterface(&mut debug).expect("the D3D12 debug layer (Graphics Tools) is needed");
            let debug = debug.expect("debug interface");
            debug.EnableDebugLayer();
            debug
                .cast::<ID3D12Debug1>()
                .expect("GPU-based validation")
                .SetEnableGPUBasedValidation(true);
        }
        let (adapter, name, _) = victory_shader::emit::host::hardware_adapter().expect("a hardware adapter");
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation.
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.expect("a device");
        let device = device.expect("device");
        let info = device.cast::<ID3D12InfoQueue>().expect("the debug layer's message queue");
        let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o12).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        }
        .expect("options 12");
        assert!(o12.RelaxedFormatCastingSupported.as_bool(), "{name}: no relaxed format casting");
        let before = errors(&info);
        assert!(before.is_empty(), "messages before the test: {before:?}");

        // SAFETY: a self-contained test on its own device.
        unsafe {
            let compile = |entry, target| -> ID3DBlob {
                let mut blob = None;
                let mut log = None;
                if D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), s!("cast"), None, None, entry, target, 0, 0, &mut blob, Some(&mut log)).is_err() {
                    let log: ID3DBlob = log.unwrap();
                    panic!("{}", String::from_utf8_lossy(std::slice::from_raw_parts(log.GetBufferPointer().cast::<u8>(), log.GetBufferSize())));
                }
                blob.unwrap()
            };
            let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize());
            let (w, r) = (compile(s!("w"), s!("cs_5_1")), compile(s!("r"), s!("cs_5_1")));
            let root_w: ID3D12RootSignature = device.CreateRootSignature(0, bytes(&w)).unwrap();
            let root_r: ID3D12RootSignature = device.CreateRootSignature(0, bytes(&r)).unwrap();
            let pso = |root: &ID3D12RootSignature, cs: &ID3DBlob| -> ID3D12PipelineState {
                device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.GetBufferPointer(), BytecodeLength: cs.GetBufferSize() },
                        ..Default::default()
                    })
                    .unwrap()
            };
            let (pso_w, pso_r) = (pso(&root_w, &w), pso(&root_r, &r));
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut fenced = 0u64;
            let buffer = |kind, bytes: u64, flags, state| -> ID3D12Resource {
                let mut b: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: bytes,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: flags,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut b,
                    )
                    .unwrap();
                b.unwrap()
            };
            let out_bytes = u64::from(texels) * 16;
            let out = buffer(D3D12_HEAP_TYPE_DEFAULT, out_bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
            let readback = buffer(D3D12_HEAP_TYPE_READBACK, out_bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: MIPS + 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            let cpu = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + (i * step) as usize };
            let gpu = |i: u32| D3D12_GPU_DESCRIPTOR_HANDLE { ptr: views.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(i * step) };

            {
                let round = 0;
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(SIZE),
                    Height: SIZE,
                    DepthOrArraySize: LAYERS as u16,
                    MipLevels: MIPS as u16,
                    Format: DXGI_FORMAT_R32_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                };
                let casts = formats(desc.Format, desc.Flags);
                assert_eq!(casts, &[DXGI_FORMAT_R9G9B9E5_SHAREDEXP]);
                let texture = committed(
                    &device,
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    None,
                    casts,
                )
                .expect("castable creation applies")
                .expect("a castable texture");
                assert!(marked(&texture));
                for m in 0..MIPS {
                    device.CreateUnorderedAccessView(
                        &texture,
                        None,
                        Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_UINT,
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2DARRAY,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2DArray: D3D12_TEX2D_ARRAY_UAV { MipSlice: m, FirstArraySlice: 0, ArraySize: LAYERS, PlaneSlice: 0 },
                            },
                        }),
                        cpu(m),
                    );
                }
                device.CreateShaderResourceView(
                    &texture,
                    Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                                MostDetailedMip: 0,
                                MipLevels: MIPS,
                                FirstArraySlice: 0,
                                ArraySize: LAYERS,
                                PlaneSlice: 0,
                                ResourceMinLODClamp: 0.0,
                            },
                        },
                    }),
                    cpu(MIPS),
                );
                let made = errors(&info);
                assert!(made.is_empty(), "creation: {made:?}");
                let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
                for seed in 0..3u32 {
                    alloc.Reset().unwrap();
                    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso_w).unwrap();
                    list.SetDescriptorHeaps(&[Some(views.clone())]);
                    // Tracked from the common state ([`committed`]), then as
                    // the last list left it.
                    let before = if seed == 0 { D3D12_RESOURCE_STATE_COMMON } else { read };
                    if before != D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
                        list.ResourceBarrier(&[crate::host::transition(&texture, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    }
                    list.SetComputeRootSignature(&root_w);
                    for m in 0..MIPS {
                        let size = SIZE >> m;
                        list.SetComputeRoot32BitConstants(0, 4, [m, size, 0, seed].as_ptr().cast(), 0);
                        list.SetComputeRootDescriptorTable(1, gpu(m));
                        list.Dispatch(size.div_ceil(4), size.div_ceil(4), LAYERS);
                    }
                    list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, read)]);
                    list.SetPipelineState(&pso_r);
                    list.SetComputeRootSignature(&root_r);
                    list.SetComputeRootDescriptorTable(1, gpu(MIPS));
                    list.SetComputeRootUnorderedAccessView(2, out.GetGPUVirtualAddress());
                    let mut base = 0;
                    for m in 0..MIPS {
                        let size = SIZE >> m;
                        list.SetComputeRoot32BitConstants(0, 4, [m, size, base, seed].as_ptr().cast(), 0);
                        list.Dispatch(size.div_ceil(4), size.div_ceil(4), LAYERS);
                        base += size * size * LAYERS;
                    }
                    list.ResourceBarrier(&[crate::host::transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.CopyResource(&readback, &out);
                    list.ResourceBarrier(&[crate::host::transition(&out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    list.Close().unwrap();
                    queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    fenced += 1;
                    queue.Signal(&fence, fenced).unwrap();
                    let started = std::time::Instant::now();
                    while fence.GetCompletedValue() < fenced {
                        assert!(started.elapsed().as_secs() < 10, "the card did not finish: {:?}", device.GetDeviceRemovedReason());
                        std::thread::yield_now();
                    }
                    let bad = errors(&info);
                    assert!(bad.is_empty(), "round {round} seed {seed}: {bad:?}");
                    let mut p = std::ptr::null_mut();
                    readback.Map(0, None, Some(&mut p)).unwrap();
                    let got = std::slice::from_raw_parts(p.cast::<[f32; 4]>(), texels as usize).to_vec();
                    readback.Unmap(0, None);
                    let mut at = 0usize;
                    let mut wrong = Vec::new();
                    for m in 0..MIPS {
                        let size = SIZE >> m;
                        for z in 0..LAYERS {
                            for y in 0..size {
                                for x in 0..size {
                                    let want = decode(word(x, y, z, m, seed));
                                    let have = got[at];
                                    if have[..3] != want || have[3] != 1.0 {
                                        wrong.push(format!("mip {m} ({x},{y},{z}): {:#010x} wants {want:?}, read {have:?}", word(x, y, z, m, seed)));
                                    }
                                    at += 1;
                                }
                            }
                        }
                    }
                    assert!(wrong.is_empty(), "{name}, round {round} seed {seed}: {} of {texels} wrong, first {:?}", wrong.len(), &wrong[..wrong.len().min(6)]);
                }
            }
        }
    }
}
