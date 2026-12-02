#include "ffx_provider_fsr3framegeneration.h"
#include "ffx_framegeneration.h"

namespace {
ffxProvider_Fsr3FrameGeneration provider;
}

extern "C" __declspec(dllexport) uint32_t victoryFfxBatchAbi()
{
    return 1;
}

extern "C" __declspec(dllexport) ffxReturnCode_t victoryFfxCreate(
    ffxContext* context, ffxCreateContextDescHeader* desc)
{
    if (!context || !desc || desc->type != FFX_API_CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATION)
        return FFX_API_RETURN_ERROR_PARAMETER;
    Allocator allocator{nullptr};
    return provider.CreateContext(context, desc, allocator);
}

extern "C" __declspec(dllexport) ffxReturnCode_t victoryFfxDestroy(ffxContext* context)
{
    if (!context || !*context)
        return FFX_API_RETURN_ERROR_PARAMETER;
    Allocator allocator{nullptr};
    return provider.DestroyContext(context, allocator);
}

extern "C" __declspec(dllexport) ffxReturnCode_t victoryFfxConfigure(
    ffxContext* context, const ffxConfigureDescHeader* desc)
{
    if (!context || !*context || !desc || desc->type != FFX_API_CONFIGURE_DESC_TYPE_FRAMEGENERATION)
        return FFX_API_RETURN_ERROR_PARAMETER;
    const auto* config = reinterpret_cast<const ffxConfigureDescFrameGeneration*>(desc);
    if (config->presentCallback || config->frameGenerationCallback
        || !(config->flags & FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY))
        return FFX_API_RETURN_ERROR_PARAMETER;
    return provider.Configure(context, desc);
}

extern "C" __declspec(dllexport) ffxReturnCode_t victoryFfxDispatch(
    ffxContext* context, const ffxDispatchDescHeader* desc)
{
    if (!context || !*context || !desc)
        return FFX_API_RETURN_ERROR_PARAMETER;
    return provider.Dispatch(context, desc);
}
