#pragma once

#include "r2kernel/wrapper/platform_task_client.hpp"

#include <algorithm>
#include <filesystem>
#include <yaml-cpp/yaml.h>

namespace platform_task_parity {

using namespace r2kernel::wrapper;

inline ByteBuffer unhex(const std::string& value) {
    ByteBuffer bytes;
    for (std::size_t i = 0; i < value.size(); i += 2)
        bytes.push_back(static_cast<std::uint8_t>(std::stoul(value.substr(i, 2), nullptr, 16)));
    return bytes;
}

// Check both the signed R2DEF packet and the exact bytes the application signs.
// HMAC values are from the Python SDK's deterministic, public test key.
inline void exercise(const YAML::Node& vectors, const std::string& fault) {
    std::size_t index = 0;
    bool replying = false;
    const auto field = [&](const char* name) { return vectors[index][name].as<std::string>(); };
    const auto sign = [&](const ByteBuffer& frame) {
        auto body = unhex(field(replying ? "reply" : "request"));
        const auto digest = field(replying ? "reply_signature" : "request_signature");
        const auto at = std::search(body.begin(), body.end(), digest.begin(), digest.end());
        if (at == body.end()) throw std::runtime_error("missing signature in fixture");
        std::fill_n(at, digest.size(), '0');
        ByteBuffer expected;
        for (const auto& part : {std::string("api.platform.v1"), field("procedure"),
                                 std::string(replying ? "msg.platform.v1/Reply" : "msg.platform.v1/Request"),
                                 replying ? field("nonce") : std::string()}) {
            expected.insert(expected.end(), part.begin(), part.end());
            expected.push_back(0);
        }
        expected.insert(expected.end(), body.begin(), body.end());
        if (frame != expected) throw std::runtime_error("platform signature frame differs on " + field("procedure"));
        if (replying) ++index;
        replying = !replying;
        return digest;
    };
    const auto exchange = [&](const std::string& procedure, const ByteBuffer& request, int timeout_ms) {
        if (procedure != field("procedure") || timeout_ms != 3000 || request != unhex(field("request")))
            throw std::runtime_error("platform request differs on " + procedure);
        auto response = unhex(field("reply"));
        if (fault == "signature") {
            const auto digest = field("reply_signature");
            const auto at = std::search(response.begin(), response.end(), digest.begin(), digest.end());
            if (at == response.end()) throw std::runtime_error("reply signature missing");
            *at = *at == '0' ? '1' : '0';
        }
        return response;
    };
    PlatformTaskClient::Options options{"cell", "test", ""};
    auto task = PlatformTaskClient::material_transfer();
    if (fault == "hash") task.definition_hash.assign(64, '0');
    if (fault == "fingerprint") std::swap(task.feedback, task.result);
    if (fault == "inner") options.inner_bytes = 1;
    if (fault == "outer") {
        options.inner_bytes = 1;
        options.outer_bytes = 2;
    }
    PlatformTaskClient client(options, task, exchange, sign, [&] { return field("nonce"); },
                              [] { return 1800000000000000000LL; });
    const auto active = client.submit_transfer("key-1", "M1", "S1", "S2");
    if (client.ledger_id() != "ledger-1" || active.task_id != "task-1" || active.state != "running" ||
        active.revision != 1 || active.cancel_requested || active.result_json || !active.progress_json ||
        YAML::Load(*active.progress_json)["phase"].as<std::string>() != "moving")
        throw std::runtime_error("incorrect platform task progress");
    const auto done = client.get_task("key-1");
    if (!done || done->revision != 2 || done->state != "succeeded" || !done->result_json ||
        YAML::Load(*done->result_json)["location"].as<std::string>() != "S2")
        throw std::runtime_error("incorrect platform task result");
    if (client.get_task("missing") || index != vectors.size())
        throw std::runtime_error("incorrect platform task lookup");
}

inline void run(const std::filesystem::path& parity) {
    const auto vectors = YAML::LoadFile((parity / "platform-task-v1.json").string());
    exercise(vectors, "");
    for (const std::string fault : {"signature", "hash", "fingerprint", "outer", "inner"}) {
        try {
            exercise(vectors, fault);
            throw std::logic_error("platform accepted " + fault);
        } catch (const std::exception& error) {
            const auto expected = fault == "signature" ? "unauthenticated" :
                                  fault == "inner" || fault == "outer" ? "payload_too_large" : "contract_mismatch";
            if (std::string(error.what()).find(expected) == std::string::npos) throw;
        }
    }
}

}  // namespace platform_task_parity
