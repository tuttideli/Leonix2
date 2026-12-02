#include <array>
#include <cstddef>
#include <cstdio>
#include <cstdlib>
#include <d3d12.h>
#include <d3d12sdklayers.h>
#include <wrl/client.h>
#include "ffx_api_dx12.h"
#include "ffx_framegeneration.h"

using Microsoft::WRL::ComPtr;
extern "C" uint32_t victoryFfxBatchAbi();
extern "C" ffxReturnCode_t victoryFfxCreate(ffxContext*, ffxCreateContextDescHeader*);
extern "C" ffxReturnCode_t victoryFfxDestroy(ffxContext*);
extern "C" ffxReturnCode_t victoryFfxConfigure(ffxContext*, const ffxConfigureDescHeader*);
extern "C" ffxReturnCode_t victoryFfxDispatch(ffxContext*, const ffxDispatchDescHeader*);

static_assert(offsetof(ffxDispatchDescFrameGeneration, reset) == 268);
static_assert(offsetof(ffxDispatchDescFrameGeneration, generationRect) == 284);
static_assert(offsetof(ffxDispatchDescFrameGeneration, frameID) == 304);
static_assert(sizeof(ffxDispatchDescFrameGeneration) == 312);

namespace {
constexpr unsigned side = 128;
void check(unsigned code, const char* what)
{
    if (code) {
        std::fprintf(stderr, "%s failed (0x%x)\n", what, code);
        std::exit(1);
    }
}
}

int main()
{
    ComPtr<ID3D12Debug> debug;
    if (SUCCEEDED(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)))) debug->EnableDebugLayer();
    ComPtr<ID3D12Device> device;
    check(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&device)), "device");
    ComPtr<ID3D12InfoQueue> messages;
    device.As(&messages);
    D3D12_COMMAND_QUEUE_DESC queueDesc{};
    ComPtr<ID3D12CommandQueue> queue;
    check(device->CreateCommandQueue(&queueDesc, IID_PPV_ARGS(&queue)), "queue");
    ComPtr<ID3D12CommandAllocator> alloc;
    check(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&alloc)), "allocator");
    ComPtr<ID3D12GraphicsCommandList> list;
    check(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc.Get(), nullptr, IID_PPV_ARGS(&list)), "list");
    check(list->Close(), "close");
    ComPtr<ID3D12Fence> fence;
    check(device->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)), "fence");

    auto texture = [&](DXGI_FORMAT format, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state) {
        D3D12_RESOURCE_DESC desc{D3D12_RESOURCE_DIMENSION_TEXTURE2D, 0, side, side, 1, 1, format, {1, 0}, D3D12_TEXTURE_LAYOUT_UNKNOWN, flags};
        const D3D12_HEAP_PROPERTIES heap{D3D12_HEAP_TYPE_DEFAULT};
        ComPtr<ID3D12Resource> resource;
        check(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, nullptr, IID_PPV_ARGS(&resource)), "texture");
        return resource;
    };
    constexpr auto read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    constexpr auto common = D3D12_RESOURCE_STATE_COMMON;
    constexpr auto rt = D3D12_RESOURCE_STATE_RENDER_TARGET;
    auto color = texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, read);
    auto depth = texture(DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, read);
    auto motion = texture(DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, read);
    auto image = [&] { return texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, common); };
    std::array output{image(), image(), image()};
    const auto colorDesc = color->GetDesc();
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
    UINT64 bytes = 0;
    device->GetCopyableFootprints(&colorDesc, 0, 1, 0, &footprint, nullptr, nullptr, &bytes);
    const D3D12_HEAP_PROPERTIES readbackHeap{D3D12_HEAP_TYPE_READBACK};
    const D3D12_RESOURCE_DESC buffer{D3D12_RESOURCE_DIMENSION_BUFFER, 0, bytes * output.size(), 1, 1, 1, DXGI_FORMAT_UNKNOWN, {1, 0}, D3D12_TEXTURE_LAYOUT_ROW_MAJOR};
    ComPtr<ID3D12Resource> readback;
    check(device->CreateCommittedResource(&readbackHeap, D3D12_HEAP_FLAG_NONE, &buffer, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, IID_PPV_ARGS(&readback)), "readback");

    D3D12_DESCRIPTOR_HEAP_DESC rtvs{D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 3};
    ComPtr<ID3D12DescriptorHeap> rtv;
    check(device->CreateDescriptorHeap(&rtvs, IID_PPV_ARGS(&rtv)), "RTVs");
    const auto rtvStart = rtv->GetCPUDescriptorHandleForHeapStart();
    const UINT stride = device->GetDescriptorHandleIncrementSize(rtvs.Type);
    auto transition = [&](ID3D12Resource* resource, D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after) {
        D3D12_RESOURCE_BARRIER barrier{};
        barrier.Transition = {resource, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after};
        list->ResourceBarrier(1, &barrier);
    };
    auto clear = [&](ID3D12Resource* resource, unsigned index, const float (&value)[4]) {
        const D3D12_CPU_DESCRIPTOR_HANDLE handle{rtvStart.ptr + index * stride};
        device->CreateRenderTargetView(resource, nullptr, handle);
        transition(resource, read, rt);
        list->ClearRenderTargetView(handle, value, 0, nullptr);
        transition(resource, rt, read);
    };
    auto surface = [](ID3D12Resource* resource, uint32_t format, uint32_t state, uint32_t usage) {
        return FfxApiResource{resource, {FFX_API_RESOURCE_TYPE_TEXTURE2D, format, side, side, 1, 1, 0, usage}, state};
    };
    constexpr auto rgba = FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM;
    constexpr auto compute = FFX_API_RESOURCE_STATE_COMPUTE_READ;
    ffxCreateBackendDX12Desc backend{{FFX_API_CREATE_CONTEXT_DESC_TYPE_BACKEND_DX12, nullptr}, device.Get()};
    ffxCreateContextDescFrameGeneration create{};
    create.header = {FFX_API_CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATION, &backend.header};
    create.flags = FFX_FRAMEGENERATION_ENABLE_DISPLAY_RESOLUTION_MOTION_VECTORS | FFX_FRAMEGENERATION_ENABLE_DEPTH_INVERTED;
    create.displaySize = create.maxRenderSize = {side, side};
    create.backBufferFormat = rgba;
    ffxContext context{};
    check(victoryFfxBatchAbi() != 1, "batch ABI");
    check(victoryFfxCreate(&context, &create.header), "create provider");

    constexpr unsigned frames = 9;
    for (unsigned id = 0; id < frames; ++id) {
        check(alloc->Reset(), "allocator reset");
        check(list->Reset(alloc.Get(), nullptr), "list reset");
        clear(color.Get(), 0, {0.31f + id * 0.04f, 0.35f, 0.43f, 1.f});
        clear(depth.Get(), 1, {0.5f, 0.f, 0.f, 0.f});
        clear(motion.Get(), 2, {0.f, 0.f, 0.f, 0.f});
        ffxConfigureDescFrameGeneration config{};
        config.header.type = FFX_API_CONFIGURE_DESC_TYPE_FRAMEGENERATION;
        config.frameGenerationEnabled = true;
        config.flags = FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY;
        config.frameID = id;
        check(victoryFfxConfigure(&context, &config.header), "configure");
        ffxDispatchDescFrameGenerationPrepareV2 prepare{};
        prepare.header.type = FFX_API_DISPATCH_DESC_TYPE_FRAMEGENERATION_PREPARE_V2;
        prepare.frameID = id;
        prepare.commandList = list.Get();
        prepare.renderSize = {side, side};
        prepare.motionVectorScale = {1.f, 1.f};
        prepare.frameTimeDelta = 65.f;
        prepare.reset = id == 0;
        prepare.cameraNear = 0.1f;
        prepare.cameraFar = 1000.f;
        prepare.cameraFovAngleVertical = 1.f;
        prepare.viewSpaceToMetersFactor = 1.f;
        prepare.depth = surface(depth.Get(), FFX_API_SURFACE_FORMAT_R32_FLOAT, compute, 0);
        prepare.motionVectors = surface(motion.Get(), FFX_API_SURFACE_FORMAT_R16G16_FLOAT, compute, 0);
        check(victoryFfxDispatch(&context, &prepare.header), "prepare");

        ffxDispatchDescFrameGeneration dispatch{};
        dispatch.header.type = FFX_API_DISPATCH_DESC_TYPE_FRAMEGENERATION;
        dispatch.commandList = list.Get();
        dispatch.presentColor = surface(color.Get(), rgba, compute, 0);
        dispatch.numGeneratedFrames = static_cast<uint32_t>(output.size());
        dispatch.reset = prepare.reset;
        dispatch.minMaxLuminance[1] = 100.f;
        dispatch.frameID = id;
        for (unsigned i = 0; i < output.size(); ++i)
            dispatch.outputs[i] = surface(output[i].Get(), rgba, FFX_API_RESOURCE_STATE_COMMON, FFX_API_RESOURCE_USAGE_UAV);
        check(victoryFfxDispatch(&context, &dispatch.header), "three-phase interpolation");

        if (id + 1 == frames) {
            for (unsigned i = 0; i < output.size(); ++i) {
                constexpr auto src = D3D12_RESOURCE_STATE_COPY_SOURCE;
                transition(output[i].Get(), common, src);
                D3D12_TEXTURE_COPY_LOCATION source{output[i].Get(), D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
                D3D12_TEXTURE_COPY_LOCATION target{readback.Get(), D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
                target.PlacedFootprint = footprint;
                target.PlacedFootprint.Offset = bytes * i;
                list->CopyTextureRegion(&target, 0, 0, 0, &source, nullptr);
                transition(output[i].Get(), src, common);
            }
        }
        check(list->Close(), "close");
        ID3D12CommandList* submitted = list.Get();
        queue->ExecuteCommandLists(1, &submitted);
        check(queue->Signal(fence.Get(), id + 1), "signal");
        check(fence->SetEventOnCompletion(id + 1, nullptr), "wait");
        check(device->GetDeviceRemovedReason(), "device status");
    }
    check(victoryFfxDestroy(&context), "destroy");
    void* mapping = nullptr;
    check(readback->Map(0, nullptr, &mapping), "map");
    const auto* pixels = static_cast<const uint8_t*>(mapping) + footprint.Footprint.RowPitch * (side / 2) + (side / 2) * 4;
    const unsigned a = pixels[0], b = pixels[bytes], c = pixels[bytes * 2];
    std::printf("AMD 4x phase values: %u %u %u\n", a, b, c);
    readback->Unmap(0, nullptr);
    if (messages) {
        for (UINT64 i = 0; i < messages->GetNumStoredMessages(); ++i) {
            SIZE_T len = 0;
            messages->GetMessage(i, nullptr, &len);
            void* data = std::malloc(len);
            auto* message = static_cast<D3D12_MESSAGE*>(data);
            messages->GetMessage(i, message, &len);
            if (message->Severity <= D3D12_MESSAGE_SEVERITY_ERROR) {
                std::fprintf(stderr, "%s\n", message->pDescription);
                std::free(data);
                return 1;
            }
            std::free(data);
        }
    }
    return a < b && b < c ? 0 : 1;
}
