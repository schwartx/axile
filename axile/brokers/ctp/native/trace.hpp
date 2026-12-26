#pragma once

// Trace is optional. The supplied function consumes synchronously borrowed
// scalars. Neither an SDK response nor its pointers cross the call boundary.
#include <type_traits>

namespace ctp::diagnostic {
inline std::atomic<AxTraceScope> scope{nullptr};
inline std::atomic<AxTraceWrite> sink{nullptr};
inline std::atomic<AxTraceCapture> capture{nullptr};
inline thread_local AxTraceContext owner{};

struct Context {
    AxTraceContext value{};
    Context() {
        if (auto take = capture.load(std::memory_order_acquire))
            value = take();
    }
};

struct Resume {
    AxTraceContext previous;
    explicit Resume(const Context &request) : previous(owner) { owner = request.value; }
    ~Resume() { owner = previous; }
};
inline std::atomic<uint64_t> high{0}, low{0};

// Same build-local location key and stripped signature as axile-trace-site.
// C++17 provides __LINE__ but no portable column.
constexpr uint32_t site(std::string_view path, uint32_t line) {
    size_t i = path.size();
    bool seen = false;
    while (i > 0) {
        if (path[i - 1] == '/' || path[i - 1] == '\\') {
            if (seen) break;
            seen = true;
        }
        --i;
    }
    uint32_t hash = 2166136261u;
    for (; i < path.size(); ++i)
        hash = (hash ^ uint8_t(path[i] == '\\' ? '/' : path[i])) * 16777619u;
    return (hash ^ line) * 16777619u;
}

template <class T> constexpr uint8_t type() {
    if constexpr (std::is_array_v<T>) {
        static_assert(std::is_same_v<std::remove_extent_t<T>, char>);
        return AX_TRACE_BYTES; // SDK fields may be GBK.
    } else if constexpr (std::is_same_v<T, string> || std::is_same_v<T, string_view>) {
        return AX_TRACE_UTF8;
    } else if constexpr (std::is_same_v<T, double>) {
        return AX_TRACE_F64;
    } else {
        static_assert(std::is_integral_v<T>);
        if constexpr (std::is_same_v<T, bool>) return AX_TRACE_BOOL;
        if constexpr (std::is_same_v<T, char> || std::is_unsigned_v<T>) return AX_TRACE_U64;
        return AX_TRACE_I64;
    }
}

template <class T> AxTraceValue cell(const T &value) {
    if constexpr (std::is_array_v<T> || std::is_same_v<T, string> || std::is_same_v<T, string_view>) {
        return {0, view(value)};
    } else if constexpr (std::is_same_v<T, double>) {
        uint64_t bits;
        std::memcpy(&bits, &value, sizeof(bits));
        return {bits, {}};
    } else if constexpr (std::is_same_v<T, char>) {
        return {uint8_t(value), {}};
    } else {
        return {uint64_t(value), {}};
    }
}

struct Signature {
    uint8_t marker[8];
    uint8_t id[sizeof(uint32_t)];
    uint8_t count;
    uint8_t types[AX_TRACE_MAX_FIELDS];
};

template <uint32_t key, class... T> void write(const T &...values) {
    static_assert(key != 0 && sizeof...(T) > 0 && sizeof...(T) <= AX_TRACE_MAX_FIELDS);
    static constexpr Signature descriptor{
        {'A','X','4','S','I','G',0xaa,0xfd},
        {uint8_t(key), uint8_t(key >> 8), uint8_t(key >> 16), uint8_t(key >> 24)},
        sizeof...(T), {type<T>()...}
    };
    if (auto emit = sink.load(std::memory_order_acquire)) {
        const AxTraceLayout layout{key, {descriptor.types, descriptor.count}, owner};
        const AxTraceValue fields[] = {cell(values)...};
        emit(high.load(), low.load(), &layout, fields);
    }
}
} // namespace ctp::diagnostic

#define AX_TRACE(...) ::ctp::diagnostic::write<::ctp::diagnostic::site(__FILE__, __LINE__)>(__VA_ARGS__)

#ifdef AXILE_TRACE_BUILD
extern "C" AX_EXPORT AxStr axile_broker_trace_build_v1() {
    static const char id[] = AXILE_TRACE_BUILD;
    return {reinterpret_cast<const uint8_t *>(id), sizeof(id) - 1};
}
extern "C" AX_EXPORT void axile_broker_trace_link_v1(uint64_t hi, uint64_t lo, AxTraceWrite emit, AxTraceScope enter,
                                                       AxTraceCapture capture, AxTraceOpen) {
    ctp::diagnostic::high.store(hi);
    ctp::diagnostic::low.store(lo);
    ctp::diagnostic::scope.store(enter);
    ctp::diagnostic::capture.store(capture, std::memory_order_release);
    ctp::diagnostic::sink.store(emit, std::memory_order_release);
}
#endif
