cmake_minimum_required(VERSION 3.23)
project(VictoryFidelityFXBatch LANGUAGES CXX)

set(FIDELITYFX "" CACHE PATH "Patched SDK Kits/FidelityFX directory")
set(GENERATED "" CACHE PATH "Generated DXIL translation units")
set(FSR3 "${FIDELITYFX}/framegeneration/fsr3")

# The standalone generator uses the regular DXGI presenter and needs neither
# vendor swapchain hooks nor optional PIX/AGS capture DLLs.
file(READ "${FIDELITYFX}/backend/dx12/ffx_dx12.cpp" dx12_backend)
string(REPLACE "#define ENABLE_PIX_CAPTURES 1" "" dx12_backend "${dx12_backend}")
string(REPLACE "#define ENABLE_AGS 1" "" dx12_backend "${dx12_backend}")
file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/ffx_dx12.cpp" "${dx12_backend}")

add_library(victory_fidelityfx_batch_dx12 SHARED
    batch-provider.cpp
    "${CMAKE_CURRENT_BINARY_DIR}/ffx_dx12.cpp"
    "${FIDELITYFX}/backend/dx12/ffx_backends_dx12.cpp"
    "${FIDELITYFX}/api/internal/ffx_assert.cpp"
    "${FIDELITYFX}/api/internal/ffx_message.cpp"
    "${FIDELITYFX}/api/internal/ffx_object_management.cpp"
    "${FSR3}/internal/ffx_frameinterpolation.cpp"
    "${FSR3}/internal/ffx_opticalflow.cpp"
    "${FSR3}/internal/ffx_provider_fsr3framegeneration.cpp"
    "${GENERATED}/ffx_frameinterpolation_shaders.cpp"
    "${GENERATED}/ffx_opticalflow_shaders.cpp"
)
target_compile_features(victory_fidelityfx_batch_dx12 PRIVATE cxx_std_20)
target_compile_definitions(victory_fidelityfx_batch_dx12 PRIVATE NOMINMAX WIN32_LEAN_AND_MEAN VICTORY_STANDALONE_FRAMEGEN)
target_compile_options(victory_fidelityfx_batch_dx12 PRIVATE /W3 /bigobj)
target_include_directories(victory_fidelityfx_batch_dx12 PRIVATE
    "${FSR3}/include"
    "${FSR3}/internal"
    "${FIDELITYFX}/framegeneration/include"
    "${FIDELITYFX}/backend/dx12"
)
target_link_libraries(victory_fidelityfx_batch_dx12 PRIVATE d3d12 dxgi dxguid)

include(CTest)
if(BUILD_TESTING)
    add_executable(victory_fidelityfx_batch_smoke batch-smoke.cpp)
    target_compile_features(victory_fidelityfx_batch_smoke PRIVATE cxx_std_20)
    target_include_directories(victory_fidelityfx_batch_smoke PRIVATE
        "${FIDELITYFX}/api/include/dx12"
        "${FIDELITYFX}/framegeneration/include"
    )
    target_link_libraries(victory_fidelityfx_batch_smoke PRIVATE victory_fidelityfx_batch_dx12 d3d12)
    add_test(NAME fidelityfx_batch_gpu COMMAND victory_fidelityfx_batch_smoke)
endif()
