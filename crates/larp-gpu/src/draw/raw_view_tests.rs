//! A raw view of a typed buffer in a table, as the card reads it.

use super::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, s};

/// The view made of a typed buffer's record is a typed one. A shader that
/// reads the entry as raw memory needs a raw view of the same bytes; a null
/// view in its place reads zeros.
#[test]
#[ignore = "requires an isolated D3D12 device and buffer registry"]
fn a_raw_table_view_of_a_typed_buffer_reads_its_bytes() {
    const HEAP: usize = 7;
    const RAW_BUFFER: u8 = 11;
    // Word `i` of the copy is `i + 1`: no right answer is the zero a null view reads.
    let fill = "RWByteAddressBuffer o : register(u0);
        [numthreads(64, 1, 1)] void main(uint i : SV_DispatchThreadID) { o.Store(i * 4, i + 1); }";
    let read = "ByteAddressBuffer v : register(t0); RWByteAddressBuffer o : register(u0);
        cbuffer C : register(b0) { uint bias, at; };
        [numthreads(1, 1, 1)] void main() { o.Store(at, v.Load(bias)); }";
    // One word at the start of the buffer, and 64 from 4 bytes past a 16-byte line on.
    let views = [
        (DXGI_FORMAT_R32_UINT, 0, 1),
        (DXGI_FORMAT_R32_FLOAT, 65, 64),
    ];

    let gpu = crate::host::host().expect("D3D12 device");
    let device: ID3D12Device = gpu.device.cast().unwrap();
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        ..Default::default()
    };
    let table = D3D12_ROOT_DESCRIPTOR_TABLE {
        NumDescriptorRanges: 1,
        pDescriptorRanges: &range,
    };
    let parameters = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: table,
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        crate::host::root_param_constants(0, 2),
    ];
    let root = crate::host::root_signature_from_params(&device, &parameters).unwrap();
    let pipeline = |source: &str| -> ID3D12PipelineState {
        let code =
            crate::host::compile(source, s!("main"), s!("cs_5_1")).expect("the test's shader");
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: borrows the live root signature for the call; the field drops nothing.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        };
        // SAFETY: a valid description whose shader outlives the call.
        unsafe { device.CreateComputePipelineState(&desc) }.unwrap()
    };
    let (fill, read) = (pipeline(fill), pipeline(read));
    let out = gpu
        .uav_buffer(crate::hostmem::Pool::Diagnostics, 256)
        .unwrap();

    // A heap of two records of the title's, the two entries of a table.
    let mut records = [0u64; 8];
    let start = records.as_mut_ptr() as u64;
    let mut heap = crate::descriptor::test_view_heap();
    heap.start = start;
    let host = heap.host().unwrap();
    crate::shadow::first_upload_tests::with_object(|bytes| {
        let base = (bytes.as_ptr() as u64).next_multiple_of(256);
        let copy = crate::shadow::find(base, 4096).unwrap();
        let recorded = gpu.new_list().unwrap();
        let list = &recorded.list;
        let mut state = State::default();
        state.live.begin();
        state.set_table(false, 0, start);
        let mut shapes = [0; 2];
        let unordered = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: the list's objects outlive the wait for its queue, and the read-back buffer is read
        // inside its size after it.
        let got = unsafe {
            list.SetDescriptorHeaps(&[Some(host.heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&fill);
            list.SetComputeRootUnorderedAccessView(1, copy.buffer.GetGPUVirtualAddress());
            list.Dispatch((copy.buffer.GetDesc().Width / 256) as u32, 1, 1);
            let readable = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
            list.ResourceBarrier(&[crate::host::transition(&copy.buffer, unordered, readable)]);
            list.SetPipelineState(&read);
            list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            for (i, (format, first, count)) in views.into_iter().enumerate() {
                let mut resource = [0u32; 14];
                (resource[0], resource[4]) = (D3D12_RESOURCE_DIMENSION_BUFFER.0 as u32, 4096);
                let mut desc = [0u32; 16];
                desc[0] = format.0 as u32;
                desc[1] = D3D12_SRV_DIMENSION_BUFFER.0 as u32;
                desc[2] = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
                (desc[4], desc[6]) = (first, count);
                (desc[10], desc[11]) = (base as u32, (base >> 32) as u32);
                let handle = start + i as u64 * 32;
                crate::descriptor::create_placed_srv(
                    std::ptr::null_mut(),
                    &resource,
                    &desc,
                    handle,
                );
                let mut resolve = || {
                    state.promoted_table_view_slot(
                        &recorded,
                        host,
                        &heap,
                        HEAP,
                        true,
                        false,
                        0,
                        i as u32,
                        RAW_BUFFER,
                        ResourceType::Srv,
                    )
                };
                let (slot, bias) = resolve().unwrap();
                assert_eq!(resolve(), Some((slot, bias)), "made once for the list");
                shapes[i] = host.slot_shape(slot);
                list.SetComputeRootDescriptorTable(0, host.gpu_handle(slot));
                list.SetComputeRoot32BitConstants(2, 2, [bias, i as u32 * 4].as_ptr().cast(), 0);
                list.Dispatch(1, 1, 1);
            }

            let kind = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..out.GetDesc()
            };
            let mut back: Option<ID3D12Resource> = None;
            let written = D3D12_RESOURCE_STATE_COPY_DEST;
            device
                .CreateCommittedResource(
                    &kind,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    written,
                    None,
                    &mut back,
                )
                .unwrap();
            let back = back.unwrap();
            list.ResourceBarrier(&[crate::host::transition(
                &out,
                unordered,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyResource(&back, &out);
            recorded.close();
            let direct = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&direct).unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            device
                .GetDeviceRemovedReason()
                .expect("the device is still there");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            data.cast::<[u32; 2]>().read()
        };
        recorded.release();
        let first = (copy.offset(base) / 4) as u32 + 1;
        assert_eq!(
            (shapes, got),
            ([RAW_BUFFER; 2], [first, first + 65]),
            "the slots' shapes and the words read"
        );
    });
}
