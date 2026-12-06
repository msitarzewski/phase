// Lab-only helper for the exact stable-diffusion.cpp GGML submodule.
// The upstream llama.cpp server uses a different RPC major version.
#include "ggml-backend.h"
#include "ggml-rpc.h"
#include <cstdlib>
#include <iostream>
#include <string>
#include <thread>
#include <cstdio>
#include <cstring>

static_assert(RPC_PROTO_MAJOR_VERSION == 10 && RPC_PROTO_MINOR_VERSION == 0 && RPC_PROTO_PATCH_VERSION == 3, "Wrong image RPC ABI");
static_assert(GGML_MAX_NAME == 160, "Wrong image tensor name ABI");

int main(int argc, char **argv) {
    if (argc == 2 && std::string(argv[1]) == "--lumen-helper-version") {
        std::cout << "LUCID_LUMEN_HELPER_V1\n";
        return 0;
    }
    if (argc != 3 && argc != 4) {
        std::cerr << "usage: lumen-rpc-helper PORT DEVICE\n";
        return 2;
    }
    char *end = nullptr;
    const long port = std::strtol(argv[1], &end, 10);
    if (end == argv[1] || *end != '\0' || port < 1 || port > 65535) {
        std::cerr << "invalid port\n";
        return 2;
    }
    if (argc == 4) {
        char* end = nullptr;
        const unsigned long long budget = std::strtoull(argv[3], &end, 10);
        if (end == argv[3] || *end != '\0' || budget < (1ULL<<30) || budget > (1ULL<<40)) return 2;
#ifdef _WIN32
        if (_putenv_s("LUCID_LUMEN_RPC_MAX_BYTES", argv[3]) != 0) return 2;
#else
        if (setenv("LUCID_LUMEN_RPC_MAX_BYTES", argv[3], 1) != 0) return 2;
#endif
        // Only the engine-managed mode has a retained stdin lifeline.
        std::thread([] { while (std::getchar() != EOF) {} std::_Exit(0); }).detach();
    }
    ggml_backend_load_all();
    auto device = ggml_backend_dev_by_name(argv[2]);
    if (device == nullptr) {
        std::cerr << "unknown GGML device\n";
        return 2;
    }
    const auto endpoint = std::string("127.0.0.1:") + std::to_string(port);
    std::cerr << "GGML RPC " << RPC_PROTO_MAJOR_VERSION << "." << RPC_PROTO_MINOR_VERSION
              << "." << RPC_PROTO_PATCH_VERSION << ", loopback " << endpoint
              << ", device " << ggml_backend_dev_name(device) << "\n";
    ggml_backend_rpc_start_server(endpoint.c_str(), nullptr, 4, 1, &device);
    return 1;
}
