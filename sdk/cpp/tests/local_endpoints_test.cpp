// The two sockets on which Control reaches this process: the Control handler
// endpoint and the endpoint for small remote Events. Other processes of the
// same IPC group can connect to them too, and Control gives up after a while.
#include "../src/core/client.cpp"
#include "fake_control_socket.hpp"

#include <functional>
#include <iostream>

namespace endpoints {
using namespace r2kernel::core;
using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;

void require(bool value, const std::string& message) {
    if (!value) throw std::runtime_error(message);
}

bool wait_until(const std::function<bool()>& condition, Clock::duration bound = 3s) {
    for (const auto deadline = Clock::now() + bound; !condition(); std::this_thread::sleep_for(2ms))
        if (Clock::now() >= deadline) return false;
    return true;
}

int connect_to(const std::string& endpoint) {
    const int descriptor = ::socket(AF_UNIX, SOCK_STREAM, 0);
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    std::memcpy(address.sun_path, endpoint.c_str(), endpoint.size() + 1);
    require(::connect(descriptor, reinterpret_cast<sockaddr*>(&address), sizeof(address)) == 0, "connect to " + endpoint);
    return descriptor;
}

std::string reply_field(const std::string& request, const char* name) {
    return json_string_field(request, name).value_or("");
}

// A pool, a fake Control and one client. Control offers channels lanes.
struct Scene {
    explicit Scene(int channels = 2) {
        require(r2kernel_shm_create(pool.c_str(), 4096, 4, &shm) == 0, "shared-memory pool");
        control.respond([this, channels](const std::string& request) -> std::string {
            const auto command = reply_field(request, "cmd");
            { std::lock_guard<std::mutex> guard(mutex); requests += request; }
            if (command == "register_control_handler") {
                std::lock_guard<std::mutex> guard(mutex);
                handler = reply_field(request, "endpoint");
            }
            if (command == "request_publish_slots")
                return "{\"res\":\"ok\",\"publish_slot_index\":1,\"queue_depth\":1,\"entry_slot_count\":1,\"subscribers\":"
                       "[{\"subscriber\":\"stamped_stream_runtime\",\"lock_name\":\"" + lock_name + "\"}]}";
            if (command != "register_subsystem")
                return "{\"res\":\"ok\",\"ok\":true,\"control_port\":41001,\"manager_peer_auth_required\":false}";
            return "{\"res\":\"ok\",\"ok\":true,\"topic_buffer_pool_name\":\"" + pool + "\","
                   "\"topic_buffer_pool_slot_size\":4096,\"topic_buffer_pool_slot_count\":4,"
                   "\"manager_peer_auth_required\":false,\"event_inline_endpoint\":\"" + inline_endpoint + "\","
                   "\"control_local_endpoint\":\"/tmp/r2k-cpp-test-unused.sock\","
                   "\"control_local_payload_policy\":\"forwarded_shm_v5\","
                   "\"control_local_protocol\":\"binary_shm_v5\",\"control_shm_min_region_bytes\":4096,"
                   "\"control_shared_buffer_slot_size\":16777216,\"control_shm_max_channels\":" + std::to_string(channels) + ","
                   "\"control_shm_max_owned_bytes\":67108864,\"control_shm_max_mapped_bytes\":67108864}";
        });
        require(r2kernel_lock_create(lock_name.c_str(), &lock) == 0, "subscriber lock");
    }
    ~Scene() {
        r2kernel_lock_close(lock); r2kernel_lock_unlink(lock_name.c_str());
        r2kernel_shm_close(shm); r2kernel_shm_unlink(pool.c_str());
    }
    static ClientOptions options() { ClientOptions options; options.subsystem_name = "endpoints_test"; return options; }
    bool requested(const std::string& text) { std::lock_guard<std::mutex> guard(mutex); return requests.find(text) != std::string::npos; }
    std::string handler_endpoint() { std::lock_guard<std::mutex> guard(mutex); return handler; }

    const std::string suffix = std::to_string(::getpid()) + "-" + std::to_string(Clock::now().time_since_epoch().count() % 1000000);
    const std::string pool = "/r2k-cpp-ends-" + suffix;
    const std::string lock_name = "/r2k-cpp-ends-lock-" + suffix;
    const std::string inline_endpoint = r2kernel_test::unique_temp_path("inline").string();
    R2KernelShmHandle* shm = nullptr;
    R2KernelLockHandle* lock = nullptr;
    r2kernel_test::FakeControl control;
    std::mutex mutex;
    std::string handler;
    std::string requests;
};

// ---- Control handler endpoint ----

// What Control does on one handler connection.
class Lane {
public:
    explicit Lane(const std::string& endpoint) : socket_(connect_to(endpoint)), state_(metrics()) {
        require(::fcntl(socket_.get(), F_SETFL, O_NONBLOCK) == 0, "nonblocking lane");
    }
    // The payload of the answer, or the text of an error frame.
    std::string call(const std::string& payload) {
        const bool changed = state_.outgoing.write({payload.begin(), payload.end()});
        std::string request;
        append_control_shm_header(request, kLocalControlKindHandlerReq);
        append_string(request, "component.caller"); append_string(request, "echo");
        append_i64(request, 1);
        const float period = 10, deadline = 1000;
        request.append(reinterpret_cast<const char*>(&period), 4); request.append(reinterpret_cast<const char*>(&deadline), 4);
        const std::uint64_t remaining = 1'000'000'000;
        for (int index = 0; index < 8; ++index) append_u8(request, static_cast<std::uint8_t>(remaining >> (index * 8)));
        const auto lease = state_.outgoing.lease(payload.size());
        append_u8(request, 1); append_string(request, lease.region_name); append_u32(request, 0);
        append_u32(request, static_cast<std::uint32_t>(lease.slot_size)); append_u32(request, 1);
        append_u32(request, static_cast<std::uint32_t>(lease.length));
        ControlShmFraming::send(socket_.get(), request, changed ? state_.outgoing.descriptor() : -1, 1000, metrics());
        auto frame = ControlShmFraming::receive(socket_.get(), 1000, metrics());
        ControlShmMetadataReader reader(frame.data);
        if (reader.kind(kLocalControlKindError)) return "error: " + std::string(reader.text());
        require(reader.kind(kLocalControlKindHandlerResp) && reader.scalar<std::uint16_t>() == 0, "a handler response");
        (void)reader.scalar<std::int64_t>();
        LocalPayloadLease response; reader.lease(response);
        const auto bytes = state_.incoming.read(response, std::move(frame.descriptor));
        return {bytes.begin(), bytes.end()};
    }
private:
    static ControlShmMetrics& metrics() { static ControlShmMetrics metrics; return metrics; }
    ControlShmDescriptor socket_;
    ControlShmConnectionState state_;
};

void silent_connections_take_no_lane() {
    Scene scene(2);
    R2KernelClient client(Scene::options());
    require(client.start_control_server([](r2kernel::wrapper::ControlRequest request) {
        r2kernel::wrapper::ControlResponse response; response.payload = request.payload; return response; }), "Control server");
    std::vector<int> silent;
    const auto connected = Clock::now();
    for (int index = 0; index < 6; ++index) silent.push_back(connect_to(scene.handler_endpoint()));
    std::this_thread::sleep_for(300ms);
    {
        Lane first(scene.handler_endpoint()), second(scene.handler_endpoint());
        require(first.call("one") == "one" && second.call("two") == "two", "Control lost its lanes to silent connections");
        Lane third(scene.handler_endpoint());
        const auto refusal = third.call("three");
        require(refusal.find("error: ") == 0 && refusal.find("channel limit") != std::string::npos, "no reason without a free lane: " + refusal);
        for (const int descriptor : silent) {
            pollfd state{descriptor, POLLIN, 0};
            char byte;
            require(::poll(&state, 1, 4000) == 1 && ::recv(descriptor, &byte, 1, MSG_DONTWAIT) == 0, "a silent connection stayed open");
            ::close(descriptor);
        }
        const auto waited = Clock::now() - connected;
        require(waited >= 1900ms && waited < 4s, "a silent connection was not closed after two seconds");
        require(first.call("still") == "still", "an idle lane of Control was closed");
    }
    client.stop_control_server();
}

// ---- Event endpoint ----

std::string deliver_request(const std::string& topic, std::int64_t timestamp, const std::string& publisher) {
    std::string request;
    append_event_inline_header(request, kEventInlineKindDeliverReq);
    append_string(request, topic); append_i64(request, timestamp); append_i64(request, timestamp + 1);
    const std::uint8_t payload = 'x';
    append_bytes(request, &payload, 1);
    if (!publisher.empty()) append_string(request, publisher); // A Control before 1.2.0 ends with the payload.
    std::string frame;
    append_u32(frame, static_cast<std::uint32_t>(request.size()));
    return frame + request;
}

// EventInlineClientCache::deliver_event of Control: two attempts of 200 ms.
// Afterwards Control writes the Event to shared memory, which counts here.
class Deliverer {
public:
    explicit Deliverer(std::string endpoint) : endpoint_(std::move(endpoint)) {}
    ~Deliverer() { if (socket_ >= 0) ::close(socket_); }
    bool deliver(const std::string& topic, std::int64_t timestamp, const std::string& publisher = "robot.base") {
        const auto request = deliver_request(topic, timestamp, publisher);
        for (int attempt = 0; attempt < 2; ++attempt) {
            if (socket_ < 0) {
                socket_ = connect_to(endpoint_);
                const timeval timeout{0, 200'000};
                (void)::setsockopt(socket_, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
            }
            char answer[4 + 7];
            if (::send(socket_, request.data(), request.size(), MSG_NOSIGNAL) == static_cast<ssize_t>(request.size())
                && ::recv(socket_, answer, sizeof(answer), MSG_WAITALL) == sizeof(answer) && answer[10] == 1) return true;
            ::close(socket_);
            socket_ = -1;
        }
        ++fallbacks;
        return false;
    }
    int fallbacks = 0;
private:
    std::string endpoint_;
    int socket_ = -1;
};

void a_slow_callback_gets_every_event_once() {
    Scene scene;
    R2KernelClient client(Scene::options());
    std::mutex mutex;
    std::vector<std::int64_t> received;
    const auto count = [&] { std::lock_guard<std::mutex> guard(mutex); return received.size(); };
    r2kernel::wrapper::EventSubscribeSpec spec;
    spec.topic = "slow"; spec.size = 64;
    spec.callback = [&](const r2kernel::wrapper::EventPayload& payload, std::int64_t timestamp) {
        if (timestamp == 1) std::this_thread::sleep_for(900ms);
        std::lock_guard<std::mutex> guard(mutex);
        if (payload.size() == 1) received.push_back(timestamp);
    };
    require(client.register_event_subscribe(spec), "subscription");
    client.start_event_transport();
    Deliverer control("/tmp/r2kernel-event-handler-endpoints_test-" + std::to_string(::getpid()) + ".sock");
    require(control.deliver("slow", 1), "an Event with a slow callback was not accepted");
    require(count() == 0, "the callback was not slow");
    // Control does not wait for the first callback; this Event goes to shared memory.
    require(!control.deliver("slow", 2) && control.fallbacks == 1, "the second Event did not wait for the first callback");
    require(wait_until([&] { return count() == 1; }), "the slow callback did not end");
    // Later Events keep their order, and nothing that Control gave up is run.
    require(control.deliver("slow", 3) && control.deliver("slow", 4), "an Event after the slow callback was not accepted");
    require(!control.deliver("unknown", 5), "an Event without a subscriber was accepted");
    require(wait_until([&] { return count() >= 3; }), "Events after the slow callback were lost");
    std::this_thread::sleep_for(100ms);
    client.stop_event_transport();
    require(received == std::vector<std::int64_t>({1, 3, 4}), "an Event ran more than once or out of order");
}

void an_inline_event_names_its_publisher() {
    Scene scene;
    R2KernelClient client(Scene::options());
    std::vector<std::string> publishers;
    r2kernel::wrapper::EventSubscribeSpec spec;
    spec.topic = "named"; spec.size = 64;
    spec.metadata_callback = [&](const auto&, const r2kernel::wrapper::EventTimingMetadata& event) {
        publishers.push_back(event.publisher + "@" + std::to_string(event.observed_at_sync_ns));
    };
    require(client.register_event_subscribe(spec), "subscription");
    require(scene.requested("\"event_inline_publisher\":true"), "Control does not know that the SDK takes the publisher");
    client.start_event_transport();
    Deliverer control("/tmp/r2kernel-event-handler-endpoints_test-" + std::to_string(::getpid()) + ".sock");
    require(control.deliver("named", 1, "robot.base_a") && control.deliver("named", 2, "robot.base_b") &&
            control.deliver("named", 3, ""), "an Event was not accepted");
    client.stop_event_transport();
    require(publishers == std::vector<std::string>({"robot.base_a@1", "robot.base_b@2", "stamped_stream_runtime@3"}),
            "wrong publishers");
}

// Control ends while this process publishes to another host.
void a_closed_control_does_not_end_the_publisher() {
    Scene scene;
    const int listener = create_unix_listener(scene.inline_endpoint);
    std::atomic<int> answered{0};
    std::thread server([&] {
        for (int index = 0; index < 2; ++index) {
            const int peer = ::accept(listener, nullptr, nullptr);
            std::uint32_t length = 0;
            std::string request;
            if (::recv(peer, &length, sizeof(length), MSG_WAITALL) == sizeof(length)) {
                request.resize(length);
                (void)::recv(peer, request.data(), length, MSG_WAITALL);
                std::string answer;
                append_u32(answer, 7);
                append_event_inline_header(answer, kEventInlineKindPublishResp); append_u8(answer, 1);
                (void)::send(peer, answer.data(), answer.size(), MSG_NOSIGNAL);
                ++answered;
            }
            ::close(peer);
        }
    });
    R2KernelClient client(Scene::options());
    r2kernel::wrapper::EventPublishSpec spec{"remote", "bytes", 64, 0};
    require(client.register_event_publish(spec), "publication");
    for (int index = 0; index < 2; ++index) {
        require(client.publish_event("remote", {1, 2, 3}, 10 + index, 0), "publish");
        std::this_thread::sleep_for(50ms); // The server closed the connection.
    }
    server.join();
    ::close(listener);
    ::unlink(scene.inline_endpoint.c_str());
    require(answered == 2, "the second Event did not reach the new connection");
}

}  // namespace endpoints

// Shared memory delivers nothing here: only the inline path is under test.
extern "C" int r2kernel_event_client_recv_ex(R2KernelEventClient*, int64_t, uint8_t*, size_t, size_t*, uint8_t*, size_t,
    size_t*, int64_t*, int64_t*, int64_t*, uint8_t*, size_t, size_t*) {
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
    return -2;
}

int main(int argc, char** argv) {
    const std::vector<std::pair<std::string, void (*)()>> checks = {
        {"lanes", endpoints::silent_connections_take_no_lane},
        {"events", endpoints::a_slow_callback_gets_every_event_once},
        {"names", endpoints::an_inline_event_names_its_publisher},
        {"publisher", endpoints::a_closed_control_does_not_end_the_publisher},
    };
    try {
        ::setenv("R2KERNEL_RESOURCE_SERVICE_MODE", "disabled", 1);
        for (const auto& [name, check] : checks)
            if (argc < 2 || name == argv[1]) check();
        std::cout << "Local endpoint checks passed\n";
        return 0;
    } catch (const std::exception& error) {
        std::cerr << error.what() << '\n';
        return 1;
    }
}
