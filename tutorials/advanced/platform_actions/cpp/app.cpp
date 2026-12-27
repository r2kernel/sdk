// Manual live fixture. The Python harness owns the ephemeral test key and the
// simulator clock. All Platform traffic goes through the actual bound Procedure.
#include "r2kernel/core/client.hpp"
#include "r2kernel/wrapper/platform_task_client.hpp"

#include <iomanip>
#include <iostream>
#include <memory>
#include <stdexcept>
#include <string>

namespace {
using namespace r2kernel::wrapper;

class App final : public AppSubsystem {
public:
    using AppSubsystem::AppSubsystem;

protected:
    bool on_initialize() override { return true; }
    bool on_start() override { return true; }
    bool on_reset() override { return true; }
    bool on_terminate() override { return true; }
};

std::string harness(const std::string& command, const ByteBuffer& frame = {}) {
    std::cout << "fixture " << command << ' ' << std::hex << std::setfill('0');
    for (auto byte : frame) std::cout << std::setw(2) << static_cast<unsigned>(byte);
    std::cout << std::endl;
    std::string value;
    if (!(std::cin >> value)) throw std::runtime_error("fixture harness disconnected");
    return value;
}

void exercise(App& app) {
    harness("bind");
    PlatformTaskClient client(
        {"cell", "app", ""}, PlatformTaskClient::material_transfer(),
        PlatformTaskClient::bound(app, "platform"),
        [](const ByteBuffer& frame) { return harness("sign", frame); },
        [] { return harness("nonce"); }, [&app] { return app.now_ns(); });

    const std::string key = "transfer-1";
    if (client.get_task(key)) throw std::runtime_error("unexpected initial task");
    const auto first = client.submit_transfer(key, "part-7", "A", "B");
    if (first.state != "queued") throw std::runtime_error("expected queued state");
    harness("tick");
    auto task = client.get_task(key).value();
    if (task.state != "running" || !task.progress_json) throw std::runtime_error("missing progress");
    std::cerr << "running " << *task.progress_json << '\n';
    while (task.state == "running") {
        harness("tick");
        task = client.get_task(key).value();
    }
    if (task.state != "succeeded" || !task.result_json || task.task_id != first.task_id)
        throw std::runtime_error("missing successful transfer result");
    std::cerr << "succeeded " << *task.result_json << '\n';
    const auto duplicate = client.submit_transfer(key, "part-7", "A", "B");
    if (duplicate.task_id != first.task_id || duplicate.state != task.state)
        throw std::runtime_error("duplicate submission changed the task");
}
}  // namespace

int main(int argc, char** argv) {
    try {
        if (argc != 4) throw std::invalid_argument("run this fixture via run.py");
        SubsystemOptions options;
        options.name = "app.production";
        options.log_level = "WARNING";
        options.user_data_path = argv[1];
        options.manifest_path = argv[2];
        options.deployment_manifest_path = argv[3];
        r2kernel::core::ClientOptions connection;
        connection.subsystem_name = options.name;
        options.core_client = std::make_shared<r2kernel::core::R2KernelClient>(connection);
        App app(options);
        app.initialize();
        if (app.state() != DeviceState::ready) throw std::runtime_error("App failed to initialize");
        app.start();
        if (app.state() != DeviceState::operating) throw std::runtime_error("App failed to start");
        exercise(app);
        app.terminate();
    } catch (const std::exception& error) {
        std::cerr << "Platform fixture failed: " << error.what() << '\n';
        return 1;
    }
}
