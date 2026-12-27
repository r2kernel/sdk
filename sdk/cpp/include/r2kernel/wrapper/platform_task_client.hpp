#pragma once

#include <array>
#include <chrono>
#include <cstdint>
#include <functional>
#include <optional>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include "r2kernel/wrapper/prepared_codec.hpp"
#include "r2kernel/wrapper/subsystem.hpp"

namespace r2kernel::wrapper {

// One required Task on one platform binding. Use on a single calling thread.
// Supply the approved Action from deployment, never learn its hash from the peer.
class PlatformTaskClient final {
public:
    struct Contract {
        std::string action_id, definition_hash, input, feedback, result;
    };

    static Contract material_transfer() {
        return {"action.material.transfer.v1",
                "c0d0902c4625fd2ad14aa08d6d5fd14d32d448b55d84f6e3c492d6561f3e8e14",
                "msg.material.transfer.v1/TransferRequest", "msg.material.transfer.v1/TransferProgress",
                "msg.material.transfer.v1/TransferResult"};
    }

    struct Options {
        std::string platform_id, key_id, ledger_id;
        std::size_t inner_bytes = 8192, outer_bytes = 16384;
        int request_ms = 3000;
    };

    struct Snapshot {
        std::string task_id, request_key, state, error;
        std::int64_t revision;
        bool cancel_requested;
        std::optional<std::string> result_json, progress_json;
    };

    // The application provides its credential store, 128-bit nonce source and synchronized clock.
    using Sign = std::function<std::string(const ByteBuffer&)>;  // HMAC-SHA256, lowercase hex
    using Nonce = std::function<std::string()>;                 // fresh 32 lowercase hex digits
    using Clock = std::function<std::int64_t()>;                // synchronized nanoseconds
    using Exchange = std::function<ByteBuffer(const std::string&, const ByteBuffer&, int)>;

    static Exchange bound(Subsystem& app, std::string binding) {
        return [&app, binding = std::move(binding)](const std::string& procedure,
                                                     const ByteBuffer& request, int timeout_ms) {
            using namespace std::chrono;
            const auto end = steady_clock::now() + milliseconds(timeout_ms);
            const auto target = app.binding_target(binding, end);
            ProcedureCallOptions options;
            options.timeout_ms = static_cast<int>(duration_cast<milliseconds>(end - steady_clock::now()).count());
            if (options.timeout_ms <= 0) throw std::runtime_error("platform binding timed out");
            options.request_type = request_ref;
            options.response_type = reply_ref;
            auto response = app.call_procedure(target, procedure, request, options);
            if (!response || !response->ok) throw std::runtime_error("platform transport error");
            return std::move(response->result_payload);
        };
    }

    PlatformTaskClient(Options options, const Contract& task, Exchange exchange, Sign sign, Nonce nonce, Clock now,
                       const SchemaContext& schemas = SchemaContext(std::vector<std::string>{}))
        : options_(std::move(options)), task_(task), exchange_(std::move(exchange)), sign_(std::move(sign)),
          nonce_(std::move(nonce)), now_(std::move(now)), request_(schemas.prepare(request_ref)),
          reply_(schemas.prepare(reply_ref)), input_(schemas.prepare(task.input)),
          feedback_(schemas.prepare(task.feedback)), result_(schemas.prepare(task.result)) {
        if (!exchange_ || !sign_ || !nonce_ || !now_ || options_.platform_id.empty() || options_.key_id.empty()
            || options_.request_ms <= 0 || !options_.inner_bytes || options_.inner_bytes >= options_.outer_bytes
            || task_.action_id.empty() || !hex(task_.definition_hash, 64)
            || request_.source() != "standard" || reply_.source() != "standard")
            throw std::invalid_argument("invalid platform options or schema");
        verify_catalog();
    }

    const std::string& ledger_id() const noexcept { return options_.ledger_id; }

    Snapshot submit_task(const std::string& request_key, CodecNodeView input) {
        check_key(request_key);
        const auto body = input_.encode_nodes(input.data, input.size, encode_).copy();
        check_size(body.size(), options_.inner_bytes);
        Fields fields{};
        fields[action_id] = text(task_.action_id);
        fields[definition_hash] = text(task_.definition_hash);
        fields[key] = text(request_key);
        fields[payload] = {R2KERNEL_NODE_BYTES, 0, 0, 0, body.data(), body.size()};
        return snapshot(call("submit_task", fields), request_key);
    }

    Snapshot submit_transfer(const std::string& request_key, const std::string& material_id,
                             const std::string& source, const std::string& destination) {
        if (task_.input != material_transfer().input) throw std::invalid_argument("not a transfer input");
        const std::array<Node, 4> input{message(3), text(material_id), text(source), text(destination)};
        return submit_task(request_key, {input.data(), input.size()});
    }

    // A signed not_found is distinct from a timeout or unauthenticated reply, which throw.
    std::optional<Snapshot> get_task(const std::string& request_key) {
        check_key(request_key);
        Fields fields{};
        fields[key] = text(request_key);
        const auto reply = call("get_task", fields);
        if (!reply.ok && reply.code == "not_found") return std::nullopt;
        return snapshot(reply, request_key);
    }

private:
    using Node = R2KernelCodecNode;
    static constexpr auto request_ref = "msg.platform.v1/Request";
    static constexpr auto reply_ref = "msg.platform.v1/Reply";

    // The prepared R2DEF node API uses positional fields, including absent optionals.
    enum RequestIndex {
        root, platform_id, ledger, key_id, nonce, signature, deadline, action_id, instance_id, key,
        task_id, session_id, generation, cursor, definition_hash, revision, sequence, ttl_ms, payload, count
    };
    using Fields = std::array<Node, count>;
    enum ReplyIndex { mac, ok, code, platform, ledger_id_field, epoch, next, items, reply_fields };
    enum ItemIndex {
        action, id, request_key_field, state, error, session, hash, kind, fingerprints, cancel_requested,
        version, seq, observed_ns, expires_ns, result, progress, item_fields
    };

    // Item views borrow response_ and decode_ until the next call. Nested payloads use separate scratch.
    struct Reply {
        bool ok;
        std::string code, generation, cursor;
        std::vector<const Node*> items;
    };

    static Node message(std::size_t size) { return {R2KERNEL_NODE_MESSAGE, 1, size, 0, nullptr, 0}; }
    static Node text(const std::string& value) {
        return {R2KERNEL_NODE_STRING, 0, 0, 0, reinterpret_cast<const std::uint8_t*>(value.data()), value.size()};
    }
    static std::string read(const Node& field) {
        if (field.kind == R2KERNEL_NODE_ABSENT || !field.data_len) return {};
        if (field.kind != R2KERNEL_NODE_STRING) throw std::runtime_error("invalid platform field");
        return {reinterpret_cast<const char*>(field.data), field.data_len};
    }
    static bool hex(const std::string& value, std::size_t size) {
        return value.size() == size && value.find_first_not_of("0123456789abcdef") == std::string::npos;
    }
    static void check_key(const std::string& value) {
        if (value.empty() || value.size() > 256) throw std::invalid_argument("invalid request key");
    }
    static void check_size(std::size_t size, std::size_t limit) {
        if (size > limit) throw std::length_error("platform payload_too_large");
    }

    std::string authenticate(const std::string& procedure, const PreparedCodec& codec, const std::string& reply_to,
                             Node* nodes, std::size_t size, Node& field) {
        const std::string placeholder(64, '0');
        const auto original = field;
        field = text(placeholder);
        const auto body = codec.encode_nodes(nodes, size, encode_);
        field = original;
        check_size(body.size, options_.outer_bytes);
        ByteBuffer frame;
        for (const auto part : std::array<std::string_view, 4>{"api.platform.v1", procedure,
                                                              codec.message_ref(), reply_to}) {
            frame.insert(frame.end(), part.begin(), part.end());
            frame.push_back(0);
        }
        frame.insert(frame.end(), body.data, body.data + body.size);
        const auto digest = sign_(frame);
        if (!hex(digest, 64)) throw std::invalid_argument("invalid HMAC output");
        return digest;
    }

    Reply call(const std::string& procedure, Fields fields) {
        const auto token = nonce_();
        if (!hex(token, 32)) throw std::invalid_argument("invalid platform nonce");
        fields[root] = message(count - 1);
        fields[platform_id] = text(options_.platform_id);
        fields[ledger] = text(options_.ledger_id);
        fields[key_id] = text(options_.key_id);
        fields[nonce] = text(token);
        fields[deadline] = {R2KERNEL_NODE_INT64, 0, 0,
                            static_cast<std::uint64_t>(now_()) + options_.request_ms * 1000000ULL, nullptr, 0};
        const auto digest = authenticate(procedure, request_, "", fields.data(), count, fields[signature]);
        fields[signature] = text(digest);
        const auto packet = request_.encode_nodes(fields.data(), count, encode_).copy();
        response_ = exchange_(procedure, packet, options_.request_ms);
        check_size(response_.size(), options_.outer_bytes);
        const auto decoded = reply_.decode_nodes(response_, decode_);
        if (!decoded.size || decoded.data[0].children_count != reply_fields ||
            reply_.encode_nodes(decoded.data, decoded.size, encode_).copy() != response_)
            throw std::runtime_error("invalid platform reply");
        std::vector<Node> nodes(decoded.data, decoded.data + decoded.size);
        auto* header = nodes.data() + nodes[0].children_start;
        const auto actual = read(header[mac]);
        const auto expected = authenticate(procedure, reply_, token, nodes.data(), nodes.size(), header[mac]);
        if (!hex(actual, 64)) throw std::runtime_error("unauthenticated platform reply");
        volatile unsigned difference = 0;
        for (std::size_t i = 0; i < actual.size(); ++i) difference = difference | (actual[i] ^ expected[i]);
        if (difference || read(header[platform]) != options_.platform_id)
            throw std::runtime_error("unauthenticated platform reply");
        const auto pinned = read(header[ledger_id_field]);
        if (pinned.empty() || (!options_.ledger_id.empty() && options_.ledger_id != pinned))
            throw std::runtime_error("platform ledger_changed");
        options_.ledger_id = pinned;
        Reply reply{header[ok].bits != 0, read(header[code]), read(header[epoch]), read(header[next]), {}};
        const auto& array = header[items];
        for (std::size_t i = 0; i < array.children_count; ++i) {
            const auto& item = decoded.data[array.children_start + i];
            if (item.children_count != item_fields) throw std::runtime_error("invalid platform item");
            reply.items.push_back(decoded.data + item.children_start);
        }
        return reply;
    }

    void verify_catalog() {
        const auto expected = "{\"feedback\":\"" + feedback_.fingerprint() + "\",\"input\":\"" +
                              input_.fingerprint() + "\",\"result\":\"" + result_.fingerprint() + "\"}";
        std::string position, generation_id;
        bool found = false;
        do {
            Fields fields{};
            if (!position.empty()) {
                fields[cursor] = text(position);
                fields[generation] = text(generation_id);
            }
            const auto page = call("describe_catalog", fields);
            if (!page.ok) throw std::runtime_error("platform " + page.code);
            if (page.generation.empty() || (!position.empty() && generation_id != page.generation))
                throw std::runtime_error("platform generation_changed");
            if (!page.cursor.empty() && (page.cursor.size() > 18 ||
                page.cursor.find_first_not_of("0123456789") != std::string::npos ||
                std::stoull(page.cursor) <= (position.empty() ? 0 : std::stoull(position))))
                throw std::runtime_error("platform invalid_cursor");
            position = page.cursor;
            generation_id = page.generation;
            for (const auto* item : page.items) {
                if (read(item[action]) != task_.action_id) continue;
                if (found || read(item[kind]) != "task" || read(item[hash]) != task_.definition_hash
                    || read(item[fingerprints]) != expected) throw std::runtime_error("platform contract_mismatch");
                found = true;
            }
        } while (!position.empty());
        if (!found) throw std::runtime_error("platform missing_required");
    }

    std::optional<std::string> nested(const Node& field, const PreparedCodec& codec) {
        if (field.kind == R2KERNEL_NODE_ABSENT) return std::nullopt;
        check_size(field.data_len, options_.inner_bytes);
        const auto raw = CodecByteView{field.data, field.data_len}.copy();
        const auto value = codec.decode_nodes(raw, nested_);
        if (codec.encode_nodes(value.data, value.size, encode_).copy() != raw)
            throw std::runtime_error("invalid nested platform payload");
        return std::string(codec.decode_json(raw, nested_));
    }

    Snapshot snapshot(const Reply& page, const std::string& request_key) {
        if (!page.ok) throw std::runtime_error("platform " + page.code);
        if (page.items.size() != 1) throw std::runtime_error("invalid platform task response");
        const auto* item = page.items[0];
        if (read(item[action]) != task_.action_id || read(item[hash]) != task_.definition_hash ||
            read(item[request_key_field]) != request_key || read(item[id]).empty() || read(item[state]).empty()
            || item[version].kind != R2KERNEL_NODE_INT64 || item[cancel_requested].kind != R2KERNEL_NODE_BOOL)
            throw std::runtime_error("platform contract_mismatch");
        return {read(item[id]), request_key, read(item[state]), read(item[error]),
                static_cast<std::int64_t>(item[version].bits), item[cancel_requested].bits != 0,
                nested(item[result], result_), nested(item[progress], feedback_)};
    }

    Options options_;
    Contract task_;
    Exchange exchange_;
    Sign sign_;
    Nonce nonce_;
    Clock now_;
    PreparedCodec request_, reply_, input_, feedback_, result_;
    ByteBuffer response_;
    CodecWorkspace encode_, decode_, nested_;
};

}  // namespace r2kernel::wrapper
