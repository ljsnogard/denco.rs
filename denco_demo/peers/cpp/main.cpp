// denco demo 的 C++ 对端（UDS，每连接一条消息）。
//
// 能力：
//   - JSON：`nlohmann/json`（object、显式 null）；
//   - MP struct MapName：`msgpack-cxx` 的 `MSGPACK_DEFINE_MAP`（str key map）；
//   - MP struct Array：`MSGPACK_DEFINE`（按位置数组；嵌套 struct 也是数组）；
//   - MP enum H：手写 H 分派（unit → 裸 variant 名；payload → 单 entry map）。
//
// 与 Rust 对端共用同一套 CLI 约定：
//   peer_cpp --role client --transport uds --path <sock> --case <id> [--evidence <dir>]
//
// 协议：先写自己的编码，再 shutdown(SHUT_WR)，读到 EOF 得到 demo 的编码，最后逐字段
// 校验语义并落证据文件（`cpp-request.bin` / `cpp-response.bin`）。
//
// C++ peer of the denco demo: JSON via nlohmann/json, MP struct via msgpack-cxx
// (`MSGPACK_DEFINE_MAP` / `MSGPACK_DEFINE`) and a hand-written H enum dispatch.

#include <arpa/inet.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

#include <msgpack.hpp>
#include <nlohmann/json.hpp>

namespace {

using json = nlohmann::json;

constexpr int TIMEOUT_SECONDS_ = 5;

[[noreturn]] void fail_(const std::string& message) {
    throw std::runtime_error(message);
}

void require_(bool condition, const std::string& message) {
    if (!condition) {
        fail_(message);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// canonical 模型（MapName 与 Array 两种布局各一个平行 struct）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct MetaArray {
    std::string lang;
    std::uint64_t weight = 0;
    MSGPACK_DEFINE(lang, weight)
};

struct RecordArray {
    std::uint64_t id = 0;
    std::string name;
    bool active = false;
    double score = 0.0;
    std::vector<std::string> tags;
    MetaArray meta;
    std::optional<std::string> note;
    MSGPACK_DEFINE(id, name, active, score, tags, meta, note)
};

struct MetaMap {
    std::string lang;
    std::uint64_t weight = 0;
    MSGPACK_DEFINE_MAP(lang, weight)
};

struct RecordMap {
    std::uint64_t id = 0;
    std::string name;
    bool active = false;
    double score = 0.0;
    std::vector<std::string> tags;
    MetaMap meta;
    std::optional<std::string> note;
    MSGPACK_DEFINE_MAP(id, name, active, score, tags, meta, note)
};

RecordArray record_array_sample_() {
    RecordArray record;
    record.id = 42u;
    record.name = "denco 互操作";
    record.active = true;
    record.score = 3.5;
    record.tags = {"rust", "json", "msgpack"};
    record.meta.lang = "zh";
    record.meta.weight = 7u;
    record.note = std::nullopt;
    return record;
}

RecordMap record_map_sample_() {
    RecordMap record;
    record.id = 42u;
    record.name = "denco 互操作";
    record.active = true;
    record.score = 3.5;
    record.tags = {"rust", "json", "msgpack"};
    record.meta.lang = "zh";
    record.meta.weight = 7u;
    record.note = std::nullopt;
    return record;
}

template <typename TyMeta>
void check_meta_(const TyMeta& meta, const std::string& source) {
    require_(meta.lang == "zh", source + "：meta.lang 不匹配");
    require_(meta.weight == 7u, source + "：meta.weight 不匹配");
}

template <typename TyRecord>
void check_record_(const TyRecord& record, const std::string& source) {
    require_(record.id == 42u, source + "：id 不匹配");
    require_(record.name == "denco 互操作", source + "：name 不匹配");
    require_(record.active, source + "：active 不匹配");
    require_(record.score == 3.5, source + "：score 不匹配");
    require_(record.tags.size() == 3 && record.tags[0] == "rust" &&
                  record.tags[1] == "json" && record.tags[2] == "msgpack",
              source + "：tags 不匹配");
    check_meta_(record.meta, source);
    require_(!record.note.has_value(), source + "：note 应为 null/nil");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP enum H（手写分派）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct Kind {
    enum class Tag { Unit, Num, Pair, Named } tag = Tag::Unit;
    std::uint64_t num = 0;
    std::uint64_t pair_a = 0;
    bool pair_b = false;
    std::uint64_t named_id = 0;
    std::vector<std::uint64_t> named_tags;
};

std::string_view kind_name_(Kind::Tag tag) {
    switch (tag) {
        case Kind::Tag::Unit:
            return "Unit";
        case Kind::Tag::Num:
            return "Num";
        case Kind::Tag::Pair:
            return "Pair";
        case Kind::Tag::Named:
            return "Named";
    }
    fail_("未知 Kind tag");
}

std::vector<Kind> batch_sample_() {
    return {
        Kind{Kind::Tag::Unit, 0u, 0u, false, 0u, {}},
        Kind{Kind::Tag::Num, 7u, 0u, false, 0u, {}},
        Kind{Kind::Tag::Pair, 0u, 1u, true, 0u, {}},
        Kind{Kind::Tag::Named, 0u, 0u, false, 7u, {1u, 2u}},
    };
}

void pack_payload_(msgpack::packer<msgpack::sbuffer>& packer, const Kind& kind) {
    switch (kind.tag) {
        case Kind::Tag::Unit:
            packer.pack_nil();
            break;
        case Kind::Tag::Num:
            packer.pack_uint64(kind.num);
            break;
        case Kind::Tag::Pair:
            packer.pack_array(2);
            packer.pack_uint64(kind.pair_a);
            packer.pack(kind.pair_b);
            break;
        case Kind::Tag::Named:
            packer.pack_map(2);
            packer.pack_str(2);
            packer.pack_str_body("id", 2);
            packer.pack_uint64(kind.named_id);
            packer.pack_str(4);
            packer.pack_str_body("tags", 4);
            packer.pack_array(static_cast<std::uint32_t>(kind.named_tags.size()));
            for (const std::uint64_t tag : kind.named_tags) {
                packer.pack_uint64(tag);
            }
            break;
    }
}

void pack_batch_h_(msgpack::sbuffer& out, const std::vector<Kind>& kinds) {
    msgpack::packer<msgpack::sbuffer> packer(out);
    packer.pack_map(2);
    packer.pack_str(2);
    packer.pack_str_body("id", 2);
    packer.pack_uint64(42u);
    packer.pack_str(5);
    packer.pack_str_body("kinds", 5);
    packer.pack_array(static_cast<std::uint32_t>(kinds.size()));
    for (const Kind& kind : kinds) {
        if (kind.tag == Kind::Tag::Unit) {
            packer.pack_str(4);
            packer.pack_str_body("Unit", 4);
            continue;
        }
        packer.pack_map(1);
        const std::string_view name = kind_name_(kind.tag);
        packer.pack_str(static_cast<std::uint32_t>(name.size()));
        packer.pack_str_body(name.data(), name.size());
        pack_payload_(packer, kind);
    }
}

const msgpack::object* find_map_value_(const msgpack::object& object,
                                       std::string_view key) {
    require_(object.type == msgpack::type::MAP, "期望 MessagePack map");
    for (std::uint32_t index = 0; index < object.via.map.size; ++index) {
        const msgpack::object_kv& entry = object.via.map.ptr[index];
        if (entry.key.type != msgpack::type::STR) {
            continue;
        }
        const std::string_view entry_key(entry.key.via.str.ptr,
                                         entry.key.via.str.size);
        if (entry_key == key) {
            return &entry.val;
        }
    }
    return nullptr;
}

std::string as_str_(const msgpack::object& object, const std::string& source) {
    require_(object.type == msgpack::type::STR, source + "：期望 str");
    return std::string(object.via.str.ptr, object.via.str.size);
}

std::uint64_t as_u64_(const msgpack::object& object, const std::string& source) {
    std::uint64_t value = 0;
    try {
        object.convert(value);
    } catch (const std::exception&) {
        fail_(source + "：期望整数");
    }
    return value;
}

Kind decode_payload_(std::string_view name, const msgpack::object& payload) {
    Kind kind;
    if (name == "Num") {
        kind.tag = Kind::Tag::Num;
        kind.num = as_u64_(payload, "H Num payload");
        return kind;
    }
    if (name == "Pair") {
        require_(payload.type == msgpack::type::ARRAY &&
                     payload.via.array.size == 2,
                 "H：Pair payload 应为 2 元素 array");
        kind.tag = Kind::Tag::Pair;
        kind.pair_a = as_u64_(payload.via.array.ptr[0], "H Pair.0");
        require_(payload.via.array.ptr[1].type == msgpack::type::BOOLEAN,
                 "H：Pair.1 应为 bool");
        kind.pair_b = payload.via.array.ptr[1].via.boolean;
        return kind;
    }
    if (name == "Named") {
        const msgpack::object* id = find_map_value_(payload, "id");
        const msgpack::object* tags = find_map_value_(payload, "tags");
        require_(id != nullptr && tags != nullptr, "H：Named 缺少 id/tags");
        require_(tags->type == msgpack::type::ARRAY,
                 "H：Named.tags 应为 array");
        kind.tag = Kind::Tag::Named;
        kind.named_id = as_u64_(*id, "H Named.id");
        for (std::uint32_t index = 0; index < tags->via.array.size; ++index) {
            kind.named_tags.push_back(
                as_u64_(tags->via.array.ptr[index], "H Named.tags[]"));
        }
        return kind;
    }
    fail_("H：未知 variant 名 " + std::string(name));
}

Kind decode_kind_h_(const msgpack::object& object) {
    if (object.type == msgpack::type::STR) {
        require_(as_str_(object, "H unit") == "Unit",
                 "H：裸标识只允许 unit variant");
        return Kind{};
    }
    require_(object.type == msgpack::type::MAP && object.via.map.size == 1,
             "H：payload variant 应为单 entry map");
    const msgpack::object_kv& entry = object.via.map.ptr[0];
    const std::string name = as_str_(entry.key, "H variant 名");
    return decode_payload_(name, entry.val);
}

std::vector<Kind> decode_batch_h_(const msgpack::object& object) {
    const msgpack::object* id = find_map_value_(object, "id");
    const msgpack::object* kinds = find_map_value_(object, "kinds");
    require_(id != nullptr && kinds != nullptr, "H：Batch 缺少 id/kinds");
    require_(as_u64_(*id, "H Batch.id") == 42u, "H：Batch.id 不匹配");
    require_(kinds->type == msgpack::type::ARRAY, "H：kinds 应为 array");
    std::vector<Kind> out;
    for (std::uint32_t index = 0; index < kinds->via.array.size; ++index) {
        out.push_back(decode_kind_h_(kinds->via.array.ptr[index]));
    }
    return out;
}

void check_batch_(const std::vector<Kind>& kinds, const std::string& source) {
    require_(kinds.size() == 4, source + "：kinds 长度应为 4");
    require_(kinds[0].tag == Kind::Tag::Unit, source + "：kinds[0] 应为 Unit");
    require_(kinds[1].tag == Kind::Tag::Num && kinds[1].num == 7u,
             source + "：kinds[1] 应为 Num(7)");
    require_(kinds[2].tag == Kind::Tag::Pair && kinds[2].pair_a == 1u &&
                 kinds[2].pair_b,
             source + "：kinds[2] 应为 Pair(1,true)");
    require_(kinds[3].tag == Kind::Tag::Named && kinds[3].named_id == 7u &&
                 kinds[3].named_tags == std::vector<std::uint64_t>{1u, 2u},
             source + "：kinds[3] 应为 Named{7,[1,2]}");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 传输（UDS）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

int connect_uds_(const std::string& path) {
    const int fd = ::socket(AF_UNIX, SOCK_STREAM, 0);
    require_(fd >= 0, "创建 UDS socket 失败");
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    require_(path.size() < sizeof(address.sun_path), "UDS 路径过长");
    std::memcpy(address.sun_path, path.c_str(), path.size());
    if (::connect(fd, reinterpret_cast<sockaddr*>(&address), sizeof(address)) !=
        0) {
        ::close(fd);
        fail_("连接 UDS 失败：" + path);
    }
    timeval timeout{};
    timeout.tv_sec = TIMEOUT_SECONDS_;
    ::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    ::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));
    return fd;
}

void write_all_(int fd, const std::string& bytes) {
    std::size_t offset = 0;
    while (offset < bytes.size()) {
        const ssize_t written =
            ::send(fd, bytes.data() + offset, bytes.size() - offset, MSG_NOSIGNAL);
        if (written > 0) {
            offset += static_cast<std::size_t>(written);
            continue;
        }
        if (written < 0 && errno == EINTR) {
            continue;
        }
        fail_("写请求失败");
    }
}

std::string read_all_(int fd) {
    std::string out;
    std::vector<char> chunk(4096);
    while (true) {
        const ssize_t count = ::read(fd, chunk.data(), chunk.size());
        if (count > 0) {
            out.append(chunk.data(), static_cast<std::size_t>(count));
            continue;
        }
        if (count == 0) {
            return out;
        }
        if (errno == EINTR) {
            continue;
        }
        fail_("读响应失败");
    }
}

std::string exchange_(const std::string& path, const std::string& request) {
    const int fd = connect_uds_(path);
    write_all_(fd, request);
    require_(::shutdown(fd, SHUT_WR) == 0, "关闭写半部失败");
    std::string response = read_all_(fd);
    ::close(fd);
    return response;
}

void write_evidence_(const std::string& dir, const std::string& name,
                     const std::string& bytes) {
    if (dir.empty()) {
        return;
    }
    std::filesystem::create_directories(dir);
    std::ofstream output(dir + "/" + name, std::ios::binary);
    require_(output.good(), "打开证据文件失败");
    output.write(bytes.data(), static_cast<std::streamsize>(bytes.size()));
    require_(output.good(), "写证据文件失败");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 请求编码 / 响应校验（按 case）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

std::string json_request_() {
    json document;
    document["id"] = 42u;
    document["name"] = "denco 互操作";
    document["active"] = true;
    document["score"] = 3.5;
    document["tags"] = json::array({"rust", "json", "msgpack"});
    document["meta"] = json{{"lang", "zh"}, {"weight", 7u}};
    document["note"] = nullptr;
    return document.dump();
}

void verify_json_(const std::string& response) {
    json document;
    try {
        document = json::parse(response);
    } catch (const std::exception& error) {
        fail_(std::string("JSON 解析 denco 响应失败：") + error.what());
    }
    require_(document.at("id").get<std::uint64_t>() == 42u, "JSON：id 不匹配");
    require_(document.at("name").get<std::string>() == "denco 互操作",
             "JSON：name 不匹配");
    require_(document.at("active").get<bool>(), "JSON：active 不匹配");
    require_(document.at("score").get<double>() == 3.5, "JSON：score 不匹配");
    const auto tags = document.at("tags").get<std::vector<std::string>>();
    require_(tags == std::vector<std::string>{"rust", "json", "msgpack"},
             "JSON：tags 不匹配");
    require_(document.at("meta").at("lang").get<std::string>() == "zh",
             "JSON：meta.lang 不匹配");
    require_(document.at("meta").at("weight").get<std::uint64_t>() == 7u,
             "JSON：meta.weight 不匹配");
    require_(document.at("note").is_null(), "JSON：note 应为 null");
}

std::string mp_mapname_request_() {
    msgpack::sbuffer buffer;
    msgpack::pack(buffer, record_map_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_mapname_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP MapName 解析 denco 响应失败：") + error.what());
    }
    RecordMap record;
    handle.get().convert(record);
    check_record_(record, "MP MapName 响应");
}

std::string mp_array_request_() {
    msgpack::sbuffer buffer;
    msgpack::pack(buffer, record_array_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_array_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP Array 解析 denco 响应失败：") + error.what());
    }
    RecordArray record;
    handle.get().convert(record);
    check_record_(record, "MP Array 响应");
}

std::string mp_enum_h_request_() {
    msgpack::sbuffer buffer;
    pack_batch_h_(buffer, batch_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_enum_h_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP enum H 解析 denco 响应失败：") + error.what());
    }
    check_batch_(decode_batch_h_(handle.get()), "MP enum H 响应");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// main
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct Args {
    std::string role;
    std::string transport;
    std::string path;
    std::string case_id;
    std::string evidence;
};

Args parse_args_(int argc, char** argv) {
    Args args;
    for (int index = 1; index < argc; ++index) {
        const std::string_view flag = argv[index];
        auto take_value = [&](std::string& target) {
            require_(index + 1 < argc, std::string("缺少取值：") + flag.data());
            target = argv[++index];
        };
        if (flag == "--role") {
            take_value(args.role);
        } else if (flag == "--transport") {
            take_value(args.transport);
        } else if (flag == "--path") {
            take_value(args.path);
        } else if (flag == "--case") {
            take_value(args.case_id);
        } else if (flag == "--evidence") {
            take_value(args.evidence);
        } else {
            fail_("未知参数：" + std::string(flag));
        }
    }
    return args;
}

}  // namespace

int main(int argc, char** argv) {
    try {
        const Args args = parse_args_(argc, argv);
        require_(args.role == "client",
                 "C++ 对端只支持 --role client（demo 是 server）");
        require_(args.transport == "uds", "C++ 对端只支持 --transport uds");
        require_(!args.path.empty(), "缺少 --path <sock>");

        std::string request;
        std::string case_id = args.case_id;
        if (case_id == "json-null") {
            request = json_request_();
        } else if (case_id == "mp-mapname") {
            request = mp_mapname_request_();
        } else if (case_id == "mp-array") {
            request = mp_array_request_();
        } else if (case_id == "mp-enum-h") {
            request = mp_enum_h_request_();
        } else {
            fail_("未知 case：" + case_id);
        }

        const std::string response = exchange_(args.path, request);
        if (case_id == "json-null") {
            verify_json_(response);
        } else if (case_id == "mp-mapname") {
            verify_mp_mapname_(response);
        } else if (case_id == "mp-array") {
            verify_mp_array_(response);
        } else {
            verify_mp_enum_h_(response);
        }

        write_evidence_(args.evidence, "cpp-request.bin", request);
        write_evidence_(args.evidence, "cpp-response.bin", response);
        std::cout << "OK peer=cpp case=" << case_id
                  << " transport=uds request_bytes=" << request.size()
                  << " response_bytes=" << response.size()
                  << " semantic=ok expected_byte_equal=false" << std::endl;
        return 0;
    } catch (const std::exception& error) {
        std::cerr << "FAIL peer_cpp: " << error.what() << std::endl;
        return 1;
    }
}
