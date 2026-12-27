// What a Subsystem still does while terminate() runs: no handler starts any
// more, and running ones delay on_terminate() for a limited time.
#include "subsystem_offline_fixture.hpp"

#include <future>

using namespace r2kernel_test;
using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;

namespace {

constexpr char kInterfaces[] =
    "provides:\n  t: {visibility: internal, contract: private.t.v1,"
    " endpoints: {controls: [set, raw], procedures: [step], operations: [work]}}\n";
constexpr char kNoProcedure[] = "procedure server is not running";
constexpr char kNoOperation[] = "operation server is not running";

std::string text(const ByteBuffer& bytes) { return {bytes.begin(), bytes.end()}; }

bool wait_until(const std::function<bool()>& condition, Clock::duration bound = 2s) {
    for (const auto deadline = Clock::now() + bound; !condition(); std::this_thread::sleep_for(2ms))
        if (Clock::now() >= deadline) return false;
    return true;
}

// Every kind of handler, behind the dispatcher that the transport calls.
struct Endpoints {
    std::shared_ptr<RecordingClient> client = std::make_shared<RecordingClient>();
    std::atomic<int> runs{0}, operations{0};
    std::function<void()> in_handler;
    std::unique_ptr<Fixture> subsystem;

    Endpoints(ManifestFiles& files, const std::string& name) {
        subsystem = std::make_unique<Fixture>(options(name, files.write(name, kInterfaces), client), [this](Fixture& self) {
            const auto run = [this] { ++runs; if (in_handler) in_handler(); };
            ControlEndpointOptions control; control.request_type = control.response_type = "bytes"; control.native_payload = true;
            ProcedureOptions procedure; procedure.request_type = procedure.response_type = "bytes";
            OperationOptions operation; operation.request_type = operation.feedback_type = operation.result_type = "bytes";
            return self.register_control_endpoint("set", [run](const ControlEndpointRequest&) { run(); return ControlEndpointResponse{}; }, control)
                && self.register_raw_control_endpoint("raw", [run](ControlRequest) { run(); return ControlResponse{}; })
                && self.register_procedure("step", [run](const ProcedureRequest&) { run(); ProcedureResponse response; response.ok = true; return response; }, procedure)
                && self.register_operation("work", [this, run](OperationRequest, OperationContext&) -> std::optional<std::string> { ++operations; run(); return "{}"; }, operation);
        });
        subsystem->initialize();
        require(subsystem->state() == DeviceState::ready, "the fixture did not initialize");
        serve();
    }
    void serve() {
        require(subsystem->start_control_server() && subsystem->start_procedure_server() && subsystem->start_operation_server(),
            "the servers did not start");
    }
    ControlResponse send(const std::string& topic, const std::string& payload = {}) {
        ControlRequest request;
        request.sender = "component.caller"; request.topic = topic;
        request.payload.assign(payload.begin(), payload.end());
        return client->dispatch(std::move(request));
    }
    ControlResponse call_procedure() { return send("procedure.call", R"({"procedure":"step","request_id":"r-1","params":null})"); }
    ControlResponse start_operation() { return send("operation.start", R"({"operation":"work","request_id":"r-2","params":{}})"); }

    void require_refusals(const std::string& when) {
        const int before = runs;
        const auto check = [&](bool value, const char* what) { if (!value) throw std::runtime_error(when + ": " + what); };
        for (const char* topic : {"set", "raw", "unknown"}) {
            const auto answer = send(topic);
            check(answer.status == 1 && answer.payload.empty(), topic);
        }
        const auto typed = send("procedure.call_typed/step");
        check(typed.status == 1 && text(typed.payload) == kNoProcedure, "typed Procedure");
        const auto call = call_procedure();
        const auto refusal = YAML::Load(text(call.payload));
        check(call.status == 0 && refusal["request_id"].as<std::string>() == "r-1" && !refusal["ok"].as<bool>()
            && refusal["error_code"].as<std::string>() == "unavailable" && refusal["error_message"].as<std::string>() == kNoProcedure,
            "JSON Procedure");
        const auto start = start_operation();
        const auto receipt = YAML::Load(text(start.payload));
        check(start.status == 0 && !receipt["accepted"].as<bool>() && receipt["error_code"].as<std::string>() == "unavailable"
            && receipt["error_message"].as<std::string>() == kNoOperation, "Operation");
        check(send("control_hello", "hello").status == 0, "the server still answers");
        check(runs == before, "a handler ran");
    }
};

void late_requests_are_refused(ManifestFiles& files) {
    Endpoints endpoints(files, "fixture.late_requests");
    auto& subsystem = *endpoints.subsystem;
    require(endpoints.send("set").status == 0 && endpoints.send("raw").status == 0, "a Control request was refused");
    require(YAML::Load(text(endpoints.call_procedure().payload))["ok"].as<bool>(), "a Procedure was refused");
    require(YAML::Load(text(endpoints.start_operation().payload))["accepted"].as<bool>(), "an Operation was refused");
    require(wait_until([&] { return endpoints.runs == 4; }), "the handlers did not run");

    // terminate() begins while on_start() still runs in another thread.
    std::promise<void> release;
    std::atomic<bool> starting{false};
    subsystem.start_hook = [&, released = release.get_future().share()](Fixture&) { starting = true; released.wait(); return true; };
    int hooks = 0;
    std::string problem;
    const auto refuse = [&](const char* when) { try { endpoints.require_refusals(when); } catch (const std::exception& error) { problem += error.what(); } };
    subsystem.terminate_hook = [&](Fixture&) { ++hooks; refuse("in the hook"); return true; };
    endpoints.client->stop_callback = [&] { refuse("after the hook"); };
    std::thread starter([&] { subsystem.start(); });
    const bool began = wait_until([&] { return starting.load(); });
    std::thread terminator([&] { subsystem.terminate(); });
    // The refusal comes with the termination itself, not with its hook.
    const bool closed = wait_until([&] { return endpoints.send("set").status == 1; });
    if (closed) refuse("before the hook");
    release.set_value();
    starter.join(); terminator.join();
    require(began && closed, "terminate() did not refuse requests while it waited for on_start()");
    require(problem.empty(), problem.c_str());
    require(hooks == 1, "on_terminate() did not run once");

    // The same object can serve again.
    endpoints.client->stop_callback = {};
    endpoints.serve();
    require(endpoints.send("set").status == 0, "a restarted server refused a request");
    subsystem.terminate();
}

void a_queued_operation_does_not_start(ManifestFiles& files) {
    Endpoints endpoints(files, "fixture.queued_operation");
    auto& subsystem = *endpoints.subsystem;
    std::promise<void> release;
    std::atomic<bool> starting{false};
    subsystem.start_hook = [&, released = release.get_future().share()](Fixture&) { starting = true; released.wait(); return true; };
    std::thread starter([&] { subsystem.start(); });
    const bool began = wait_until([&] { return starting.load(); });
    // terminate() begins after the Operation was admitted and before its worker exists.
    std::thread terminator;
    bool closed = false;
    endpoints.client->registration_callback = [&] {
        if (terminator.joinable()) return;
        terminator = std::thread([&] { subsystem.terminate(); });
        closed = wait_until([&] { return endpoints.send("set").status == 1; });
    };
    const auto receipt = YAML::Load(text(endpoints.start_operation().payload));
    endpoints.client->registration_callback = {};
    std::string state;
    const auto query = R"({"request_id":"q","operation_id":")" + receipt["operation_id"].as<std::string>("") + "\"}";
    (void)wait_until([&] {
        state = YAML::Load(text(endpoints.send("operation.query", query).payload))["state"].as<std::string>("");
        return state == "canceled" || state == "succeeded";
    });
    release.set_value();
    starter.join(); terminator.join();
    require(began && closed, "terminate() did not refuse requests while it waited for on_start()");
    require(receipt["accepted"].as<bool>(), "the Operation was not admitted");
    require(endpoints.operations == 0 && state == "canceled", "an Operation started after terminate() began");
}

void running_handlers_delay_the_hook(ManifestFiles& files) {
    // A handler that ends in time has ended when the hook runs; a blocked one
    // delays the hook for one second, however many there are.
    for (const bool blocked : {false, true}) {
        Endpoints endpoints(files, blocked ? "fixture.blocked_handlers" : "fixture.slow_handlers");
        std::promise<void> release;
        const auto released = release.get_future().share();
        std::atomic<int> ended{0};
        endpoints.in_handler = [&] { (void)released.wait_for(blocked ? 20s : 200ms); ++ended; };
        std::vector<std::thread> callers;
        for (const char* topic : {"set", "raw"}) callers.emplace_back([&, topic] { endpoints.send(topic); });
        callers.emplace_back([&] { endpoints.call_procedure(); });
        const bool running = wait_until([&] { return endpoints.runs == 3; });
        Clock::duration waited{};
        int ended_before = -1;
        const auto began = Clock::now();
        endpoints.subsystem->terminate_hook = [&](Fixture&) { waited = Clock::now() - began; ended_before = ended; return true; };
        endpoints.subsystem->terminate();
        release.set_value();
        for (auto& caller : callers) caller.join();
        require(running, "the handlers did not run");
        if (blocked) require(ended_before == 0 && waited >= 900ms && waited < 2s, "blocked handlers did not delay the hook for one second");
        else require(ended_before == 3 && waited < 900ms, "the hook did not wait for the running handlers");
    }
}

void a_handler_that_ends_its_subsystem_does_not_delay_the_hook(ManifestFiles& files) {
    Endpoints endpoints(files, "fixture.ending_handler");
    Clock::duration waited = 1h;
    endpoints.in_handler = [&] { const auto began = Clock::now(); endpoints.subsystem->terminate(); waited = Clock::now() - began; };
    int hooks = 0;
    endpoints.subsystem->terminate_hook = [&](Fixture&) { ++hooks; return true; };
    // terminate() clears the fixture's dispatcher, so call a copy.
    const auto dispatch = endpoints.client->dispatch;
    ControlRequest request; request.sender = "component.caller"; request.topic = "set";
    (void)dispatch(std::move(request));
    require(hooks == 1 && waited < 500ms, "a handler that calls terminate() waited for itself");
}

// What delays on_terminate() ends only after the hook has run. The limit is for a
// hook that never runs: the case then fails instead of blocking the test.
struct HookGate {
    std::promise<void> called;
    std::shared_future<void> future = called.get_future().share();
    Clock::time_point began;
    Clock::duration waited{};
    std::atomic<bool> passed{false};

    void hold() { passed = future.wait_for(5s) == std::future_status::ready; }
    void terminate(Fixture& subsystem) {
        subsystem.terminate_hook = [this](Fixture&) { waited = Clock::now() - began; called.set_value(); return true; };
        began = Clock::now();
        subsystem.terminate();
    }
    // terminate() gives Operations 1.5 s in total.
    void require_grace() const {
        require(passed, "on_terminate() did not run");
        require(waited >= 1400ms && waited < 2500ms, "Operations did not delay the hook for 1.5 seconds");
    }
};

void a_stuck_operation_delays_the_hook_for_a_limited_time(ManifestFiles& files) {
    Endpoints endpoints(files, "fixture.stuck_operation");
    HookGate gate;
    std::atomic<int> transport_stops{-1};
    endpoints.in_handler = [&] {
        gate.hold();
        std::this_thread::sleep_for(100ms);
        transport_stops = endpoints.client->event_stops.load();
    };
    const auto receipt = YAML::Load(text(endpoints.start_operation().payload));
    const bool running = wait_until([&] { return endpoints.runs == 1; });
    gate.terminate(*endpoints.subsystem);
    const int stops = transport_stops;
    require(receipt["accepted"].as<bool>() && running, "the Operation did not run");
    gate.require_grace();
    require(stops == 0, "terminate() returned, or stopped the Event transport, while a handler was running");
}

// Control does not answer while an Operation is being accepted: at its first
// topic, or at its last one, after which only the worker is missing.
void check_unfinished_admission(ManifestFiles& files, int blocked_topic) {
    Endpoints endpoints(files, "fixture.unfinished_admission_" + std::to_string(blocked_topic));
    HookGate gate;
    std::atomic<int> topics{0};
    endpoints.client->registration_callback = [&] { if (++topics == blocked_topic) gate.hold(); };
    std::string receipt;
    std::thread caller([&] { receipt = text(endpoints.start_operation().payload); });
    const bool blocked = wait_until([&] { return topics == blocked_topic; });
    gate.terminate(*endpoints.subsystem);
    caller.join();
    require(blocked, "the Operation did not reach its topics");
    gate.require_grace();
    const auto answer = YAML::Load(receipt);
    require(endpoints.operations == 0 && !answer["accepted"].as<bool>(), "an Operation started after terminate() began");
    require(answer["error_code"].as<std::string>() == "unavailable" && answer["error_message"].as<std::string>() == kNoOperation,
        "the refusal does not say that the server ended");

    // Nothing of the refused Operation is left to wait for.
    endpoints.client->registration_callback = {};
    endpoints.serve();
    const auto began = Clock::now();
    endpoints.subsystem->terminate_hook = {};
    endpoints.subsystem->terminate();
    require(Clock::now() - began < 900ms, "a refused Operation delayed the next termination");
}

void an_operation_without_topics_does_not_delay_the_hook(ManifestFiles& files) {
    Endpoints endpoints(files, "fixture.no_topics");
    endpoints.client->reject_next_resource = true;
    const auto answer = YAML::Load(text(endpoints.start_operation().payload));
    require(!answer["accepted"].as<bool>() && answer["error_code"].as<std::string>() == "resource_exhausted",
        "an Operation without topics was not refused");
    const auto began = Clock::now();
    endpoints.subsystem->terminate();
    require(Clock::now() - began < 900ms, "a refused Operation delayed the termination");
}

// Each case waits for the whole grace, so they run side by side.
void operations_delay_the_hook_for_a_limited_time(ManifestFiles& files) {
    std::vector<std::pair<const char*, std::future<void>>> checks;
    checks.emplace_back("stuck handler: ", std::async(std::launch::async, [&] { a_stuck_operation_delays_the_hook_for_a_limited_time(files); }));
    checks.emplace_back("first topic: ", std::async(std::launch::async, [&] { check_unfinished_admission(files, 1); }));
    checks.emplace_back("last topic: ", std::async(std::launch::async, [&] { check_unfinished_admission(files, 3); }));
    std::string problems;
    for (auto& [name, check] : checks)
        try { check.get(); } catch (const std::exception& error) { problems += std::string(name) + error.what() + "; "; }
    require(problems.empty(), problems.c_str());
}

}  // namespace

int main() {
    return run_offline_suite("Subsystem termination",
        {late_requests_are_refused, a_queued_operation_does_not_start, running_handlers_delay_the_hook,
         operations_delay_the_hook_for_a_limited_time, an_operation_without_topics_does_not_delay_the_hook,
         a_handler_that_ends_its_subsystem_does_not_delay_the_hook});
}
