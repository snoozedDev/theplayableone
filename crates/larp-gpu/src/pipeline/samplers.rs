//! Static samplers given to NVIDIA's driver in one order in every run.
//!
//! On Windows the driver gives each distinct static sampler a place in a
//! table of the device's when a root signature with it is made, first come
//! first served, and a compiled pipeline holds its samplers' places. So does
//! its cached blob (`super::blobs`), and the driver takes the blob in a later run
//! whatever the places are then: the pipeline samples through other samplers,
//! with no error. The pipeline workers' order differs from run to run, so a
//! first start was right and the next ones showed blocky shadows and dark
//! skin (larpcity/larp #1858, #3431; gamingwithhomie/larp #1554, #1607).
//!
//! So the title's 27 static samplers ([`TITLE`]) are made right after the
//! device, in the table's order, and kept ([`prime`]). The places are part of
//! a blob's name ([`places`]): blobs written before this are not read.
//! Only VODKA's own blob names change: the serialized root signatures stay
//! byte for byte the same, so the driver's own shader cache still serves
//! what it holds, and pipelines without static samplers, AMD and Intel are as
//! before.
//!
//! NVIDIA's Linux driver, under Wine (vkd3d-proton), numbers them too, with
//! two differences. A sampler gets its number when the first pipeline whose
//! root signature holds it is made, not with the root signature, and loses it
//! when the last such pipeline is released. And a blob made under other
//! numbers is compiled again in full, also without an error, so a start with
//! every blob on disk could take minutes (skuza-oss/vodka #2661). So there one
//! small compute pipeline whose root signature holds all of [`TITLE`] is made
//! first and kept ([`pin`]).

use std::sync::{Mutex, OnceLock};

use larp_shader::emit::StaticSampler;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
use windows::core::{IUnknown, Interface, s};

/// Filter, the three address modes, LOD bias (bits), anisotropy, comparison,
/// border, least and greatest LOD (bits).
type Words = [u32; 10];

/// Every static sampler of the title's shaders and of `shaders/replace`
/// (25 from larpcity/larp #1858 + 2 pixel-shader samplers from #3431).
/// Append only: an entry's index is its place, which blobs are named by.
const TITLE: [Words; 27] = [
    [0x15, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x4, 0x4, 0x3, 0x0, 0x1, 0x4, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x3, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x3, 0x3, 0x3, 0x0, 0x1, 0x4, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x4, 0x4, 0x4, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x8, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x2, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0xbf000000, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    // #3431: remaining two pixel-shader static samplers (linear mirror, point clamp/clamp/wrap)
    [0x15, 0x2, 0x2, 0x2, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
];

/// Part of the name of every blob with static samplers ([`places`]). Bumped
/// when a release must pass over earlier blobs with static samplers on
/// NVIDIA without touching serialized root signatures or the driver's
/// own shader cache.
const GENERATION: u32 = 1;

/// The samplers made, by place, and what holds them in the driver: kept, so
/// that it keeps the places.
struct Made {
    samplers: Vec<Words>,
    /// Root signatures, or pipelines under Wine ([`hold`]).
    _held: Vec<IUnknown>,
}

// SAFETY: D3D12 objects are free-threaded; these are only held.
unsafe impl Send for Made {}

/// Set by [`prime`] where the order matters (NVIDIA).
static MADE: OnceLock<Mutex<Made>> = OnceLock::new();

/// Makes the title's samplers in their order. Called right after the device
/// is made, before anything else has a static sampler.
pub(crate) fn prime(device: &ID3D12Device) {
    if !nvidia(device) {
        return;
    }
    if crate::host::on_wine() {
        match hold(device, &TITLE) {
            Ok(held) => {
                tracing::info!(
                    samplers = TITLE.len(),
                    "static samplers: held by a first pipeline, in a fixed order (NVIDIA under Wine)"
                );
                let _ = MADE.set(Mutex::new(Made { samplers: TITLE.to_vec(), _held: vec![held] }));
            }
            // Blobs keep their names without places, which are read whatever the
            // order is: a wrong one costs a compile here, not a wrong sampler.
            Err(e) => {
                tracing::warn!(error = %e, "static samplers: no pipeline to hold them, cached pipelines may be compiled again at a start")
            }
        }
        return;
    }
    let mut held = Vec::with_capacity(TITLE.len());
    for w in &TITLE {
        match hold(device, std::slice::from_ref(w)) {
            Ok(root) => held.push(root),
            Err(e) => {
                tracing::warn!(error = %e, sampler = ?w, "static samplers: one was refused, pipelines with any are not kept");
                let _ = MADE.set(Mutex::new(Made { samplers: Vec::new(), _held: held }));
                return;
            }
        }
    }
    tracing::info!(samplers = held.len(), "static samplers: made first, in a fixed order (NVIDIA)");
    let _ = MADE.set(Mutex::new(Made { samplers: TITLE.to_vec(), _held: held }));
}

/// What the name of a blob takes besides its root signature: the places of
/// its samplers. Empty without samplers and where the order does not matter.
/// For a sampler not in [`TITLE`] the place is this run's own, and so is the
/// name: a later run never reads the blob. Call before the root signature is
/// made.
pub(crate) fn places(device: &ID3D12Device, samplers: &[StaticSampler]) -> Vec<u8> {
    let Some(made) = MADE.get().filter(|_| !samplers.is_empty()) else {
        return Vec::new();
    };
    let mut made = made.lock().unwrap_or_else(|e| e.into_inner());
    let Made { samplers: list, _held: held } = &mut *made;
    places_in(
        list,
        samplers,
        || {
            RUN_OWN.set(true);
            run()
        },
        |w| match hold(device, std::slice::from_ref(w)) {
            Ok(object) => held.push(object),
            Err(e) => tracing::warn!(error = %e, "static samplers: refused"),
        },
    )
}

thread_local! {
    /// A name [`places`] made on this thread since [`take_run_own`] holds
    /// this run's own number.
    static RUN_OWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a name [`places`] made on this thread since the last call holds
/// this run's own number: its blob is never read in a later run, which must
/// not pass the pipeline over for it (`super::manifest`).
pub(crate) fn take_run_own() -> bool {
    RUN_OWN.replace(false)
}

/// What [`places`] puts in this run's names, for the identity of the
/// pipelines' warm manifest (`super::manifest`): nothing where the order does
/// not matter, the places of [`TITLE`] when [`prime`] made it whole, or this
/// run's own places when it refused one.
pub(crate) fn identity() -> &'static [u8] {
    let Some(made) = MADE.get() else {
        return b"unordered";
    };
    let made = made.lock().unwrap_or_else(|e| e.into_inner());
    if made.samplers.starts_with(&TITLE) {
        b"title places"
    } else {
        b"this run's places"
    }
}

fn places_in(
    made: &mut Vec<Words>,
    samplers: &[StaticSampler],
    run: impl Fn() -> u128,
    mut unlisted: impl FnMut(&Words),
) -> Vec<u8> {
    let mut places = Vec::with_capacity(samplers.len());
    for s in samplers {
        let w = words(s);
        let place = made.iter().position(|m| *m == w).unwrap_or_else(|| {
            tracing::warn!(sampler = ?w, "static samplers: one not in the list, its pipelines are compiled at every start");
            unlisted(&w);
            made.push(w);
            made.len() - 1
        });
        places.push((place as u32, (TITLE.get(place) != Some(&w)).then(&run)));
    }
    encode(&places)
}

fn encode(places: &[(u32, Option<u128>)]) -> Vec<u8> {
    if places.is_empty() {
        return Vec::new();
    }
    let mut name = b"sampler places".to_vec();
    name.extend(GENERATION.to_le_bytes());
    for &(place, run) in places {
        name.extend(place.to_le_bytes());
        if let Some(run) = run {
            name.extend(run.to_le_bytes());
        }
    }
    name
}

fn run() -> u128 {
    static RUN: OnceLock<u128> = OnceLock::new();
    *RUN.get_or_init(|| std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos()) ^ u128::from(std::process::id()) << 96)
}

fn nvidia(device: &ID3D12Device) -> bool {
    // SAFETY: plain calls on live objects.
    unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .is_ok_and(|d| d.VendorId == 0x10de)
    }
}

fn words(s: &StaticSampler) -> Words {
    let [u, v, w] = s.address;
    [
        s.filter,
        u,
        v,
        w,
        s.mip_lod_bias.to_bits(),
        s.max_anisotropy,
        s.comparison,
        s.border,
        s.min_lod.to_bits(),
        s.max_lod.to_bits(),
    ]
}

/// What gives `samplers` their places and keeps them while it lives: their
/// root signature, or under Wine a pipeline with it.
fn hold(device: &ID3D12Device, samplers: &[Words]) -> windows::core::Result<IUnknown> {
    if crate::host::on_wine() { pin(device, samplers)?.cast() } else { root_with(device, samplers)?.cast() }
}

/// A compute pipeline that does nothing, whose root signature holds
/// `samplers`: NVIDIA's Linux driver numbers them in their order when it is
/// made, used by the shader or not, and they keep the numbers while it lives.
fn pin(device: &ID3D12Device, samplers: &[Words]) -> windows::core::Result<ID3D12PipelineState> {
    let root = root_with(device, samplers)?;
    let code = crate::host::compile("[numthreads(1, 1, 1)] void main() {}", s!("main"), s!("cs_5_1"))?;
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: borrows the live root signature for the call; the field drops nothing.
        pRootSignature: unsafe { std::mem::transmute_copy(&root) },
        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
        ..Default::default()
    };
    // SAFETY: a valid description whose root signature and shader outlive the call.
    unsafe { device.CreateComputePipelineState(&desc) }
}

fn root_with(device: &ID3D12Device, samplers: &[Words]) -> windows::core::Result<ID3D12RootSignature> {
    root(device, &[], samplers)
}

fn root(
    device: &ID3D12Device,
    parameters: &[D3D12_ROOT_PARAMETER],
    samplers: &[Words],
) -> windows::core::Result<ID3D12RootSignature> {
    let samplers: Vec<_> = samplers
        .iter()
        .zip(0..)
        .map(|(w, register)| D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER(w[0] as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(w[1] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(w[2] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(w[3] as i32),
            MipLODBias: f32::from_bits(w[4]),
            MaxAnisotropy: w[5],
            ComparisonFunc: D3D12_COMPARISON_FUNC(w[6] as i32),
            BorderColor: D3D12_STATIC_BORDER_COLOR(w[7] as i32),
            MinLOD: f32::from_bits(w[8]),
            MaxLOD: f32::from_bits(w[9]),
            ShaderRegister: register,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        })
        .collect();
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: samplers.len() as u32,
        pStaticSamplers: samplers.as_ptr(),
        ..Default::default()
    };
    // SAFETY: the description points at `parameters` and `samplers`, which live
    // through the call; the blob is read before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampler(w: &Words) -> StaticSampler {
        StaticSampler {
            filter: w[0],
            address: [w[1], w[2], w[3]],
            mip_lod_bias: f32::from_bits(w[4]),
            max_anisotropy: w[5],
            comparison: w[6],
            border: w[7],
            min_lod: f32::from_bits(w[8]),
            max_lod: f32::from_bits(w[9]),
        }
    }

    #[test]
    fn the_titles_samplers_are_distinct() {
        let distinct: std::collections::HashSet<_> = TITLE.iter().collect();
        assert_eq!(distinct.len(), TITLE.len());
    }

    #[test]
    fn places_lookup_encodes_title_and_unlisted_with_generation() {
        use std::cell::Cell;
        let root = b"a serialized root signature".as_slice();
        let named = |places: &[u8]| super::super::blobs::name("compute", &[root, places].concat(), &[b"code"], "");
        let tag = |places: &[u32]| {
            let mut bytes = b"sampler places".to_vec();
            bytes.extend(GENERATION.to_le_bytes());
            places.iter().for_each(|p| bytes.extend(p.to_le_bytes()));
            bytes
        };
        let run_id = 0x0123_4567_89ab_cdef_0011_2233_4455_6677u128;
        let runs = Cell::new(0);
        let run = || {
            runs.set(runs.get() + 1);
            run_id
        };
        let made_now = Cell::new(0);
        let mut made = TITLE.to_vec();

        for (i, w) in TITLE.iter().enumerate() {
            let now = places_in(&mut made, &[sampler(w)], run, |_| made_now.set(made_now.get() + 1));
            assert_eq!(now, tag(&[i as u32]));
        }
        let two = places_in(&mut made, &[sampler(&TITLE[3]), sampler(&TITLE[5])], run, |_| unreachable!());
        assert_eq!(two, tag(&[3, 5]));
        assert_eq!((runs.get(), made_now.get(), made.len()), (0, 0, TITLE.len()));

        let mut other = TITLE[0];
        other[4] = 0.25f32.to_bits();
        let first = places_in(&mut made, &[sampler(&TITLE[2]), sampler(&other)], run, |w| {
            assert_eq!(*w, other);
            made_now.set(made_now.get() + 1);
        });
        let mut own = tag(&[2, TITLE.len() as u32]);
        own.extend(run_id.to_le_bytes());
        assert_eq!(first, own);
        assert_eq!((runs.get(), made_now.get(), made.len(), made[TITLE.len()]), (1, 1, TITLE.len() + 1, other));
        assert!(places_in(&mut made, &[], run, |_| unreachable!()).is_empty());
        assert_eq!(named(&[]), super::super::blobs::name("compute", root, &[b"code"], ""));
    }

    /// Blobs are made after one order of first use and loaded on a new device
    /// after another, with and without [`pin`] first. The loads without it are
    /// only reported: they take as long as a compile while the driver numbers
    /// samplers by first use.
    #[test]
    #[ignore = "requires an NVIDIA card under Proton; run alone with __GL_SHADER_DISK_CACHE=0"]
    fn blobs_load_fast_whatever_sampler_comes_first() {
        use std::time::{Duration, Instant};
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;

        const USED: usize = 8;
        const PIPELINES: usize = 3;

        // Long enough that the driver compiles it for far longer than it reads a blob.
        let sources: Vec<String> = (0..PIPELINES)
            .map(|seed| {
                let samplers: String = (0..USED).map(|i| format!("SamplerState s{i} : register(s{i});\n")).collect();
                let steps: String = (0..300)
                    .map(|i| {
                        format!(
                            "x = {seed}.37 + {i}; v = sin(v * k.yzwx + x) + sqrt(abs(v.yzwx * x));
                            if (v.x > x) v += t.SampleLevel(s{}, v.xy, 0) * pow(abs(v.zwxy), 1.7 + x);\n",
                            i % USED
                        )
                    })
                    .collect();
                format!(
                    "RWByteAddressBuffer o : register(u0); Texture2D<float4> t : register(t0);
                    cbuffer C : register(b0) {{ float4 k; }};
                    {samplers}
                    [numthreads(8, 8, 1)] void main(uint3 id : SV_DispatchThreadID) {{
                        float4 v = k + id.xyzx; float x;
                        {steps}
                        o.Store4(id.x * 16, asuint(v));
                    }}"
                )
            })
            .collect();
        let codes: Vec<Vec<u8>> = sources
            .iter()
            .map(|source| crate::host::compile(source, s!("main"), s!("cs_5_1")).expect("the test's shader"))
            .collect();

        // SAFETY: set before this process makes its first device, by its only test.
        unsafe { std::env::set_var("VKD3D_CONFIG", "pipeline_library_app_cache") };
        // A new device each time: the last one is released with everything made on it.
        let run = |pinned: bool, first: &[usize], blobs: &[Vec<u8>]| -> (Duration, Vec<Vec<u8>>) {
            let mut device: Option<ID3D12Device> = None;
            // SAFETY: a plain creation into our own pointer.
            unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.expect("a D3D12 device");
            let device = device.unwrap();
            assert!(nvidia(&device), "the first adapter is no NVIDIA card");
            let mut held = Vec::new();
            if pinned {
                held.push(pin(&device, &TITLE).expect("the pipeline that holds the samplers"));
            }
            held.extend(first.iter().map(|&i| pin(&device, &TITLE[i..=i]).unwrap()));
            let root = used_by(&device, &TITLE[..USED]);
            let mut times = Vec::new();
            let mut made = Vec::new();
            for (i, code) in codes.iter().enumerate() {
                let cached = blobs.get(i).map_or_else(Default::default, |b| D3D12_CACHED_PIPELINE_STATE {
                    pCachedBlob: b.as_ptr().cast(),
                    CachedBlobSizeInBytes: b.len(),
                });
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    // SAFETY: borrows the live root signature for the call; the field drops nothing.
                    pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    CachedPSO: cached,
                    ..Default::default()
                };
                let start = Instant::now();
                // SAFETY: a valid description; its root signature, shader and blob outlive the call.
                let pso: ID3D12PipelineState =
                    unsafe { device.CreateComputePipelineState(&desc) }.expect("made, and its blob taken");
                times.push(start.elapsed());
                // SAFETY: the blob's own bytes, copied before it is released.
                made.push(unsafe {
                    let blob = pso.GetCachedBlob().unwrap();
                    std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
                });
                held.push(pso);
            }
            times.sort();
            (times[PIPELINES / 2], made)
        };

        let mut pinned_times = None;
        for pinned in [false, true] {
            let (compile, blobs) = run(pinned, &[], &[]);
            let (same, _) = run(pinned, &[], &blobs);
            let (other, _) = run(pinned, &[7, 20, 3, 11, 0, 5], &blobs);
            eprintln!(
                "pinned {pinned}: compiled in {compile:?}; loaded after the same order {same:?}, another {other:?}"
            );
            pinned_times = Some((compile, other));
        }
        let (compile, other) = pinned_times.unwrap();
        assert!(other * 5 < compile, "a blob took {other:?} to load, its pipeline {compile:?} to compile");
    }

    /// A root signature as the test's shaders need it, with `samplers` from s0.
    fn used_by(device: &ID3D12Device, samplers: &[Words]) -> ID3D12RootSignature {
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            ..Default::default()
        };
        let parameter = |kind, anonymous| D3D12_ROOT_PARAMETER {
            ParameterType: kind,
            Anonymous: anonymous,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        root(
            device,
            &[
                parameter(D3D12_ROOT_PARAMETER_TYPE_UAV, D3D12_ROOT_PARAMETER_0 { Descriptor: Default::default() }),
                parameter(
                    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS { Num32BitValues: 4, ..Default::default() },
                    },
                ),
                parameter(
                    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &range,
                        },
                    },
                ),
            ],
            samplers,
        )
        .expect("the test's root signature")
    }
}
