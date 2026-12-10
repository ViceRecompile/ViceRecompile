// Auto-generated stub shim for xbox-only DLL `XboxBvhBuilder.dll`.
// Every export logs its name + first 4 register args, returns 0.
// shortcut: generic (i64,i64,i64,i64)->i64 signature; upgrade per-function
// when log output shows wrong interpretation.
#include <windows.h>
#include <cstdint>
#include <cstdio>
#include <cstdarg>
#include <cstring>

namespace {
    FILE* g_log = nullptr;
    CRITICAL_SECTION g_lock;

    void open_log() {
        if (g_log) return;
        char p[MAX_PATH]; GetModuleFileNameA(nullptr, p, MAX_PATH);
        char* s = strrchr(p, '\\'); if (s) *s = 0;
        char lp[MAX_PATH]; snprintf(lp, sizeof lp, "%s\\xboxbvhbuilder_shim.log", p);
        fopen_s(&g_log, lp, "a");
    }
    void log_line(const char* fmt, ...) {
        if (!g_log) open_log();
        if (!g_log) return;
        EnterCriticalSection(&g_lock);
        va_list ap; va_start(ap, fmt); vfprintf(g_log, fmt, ap); va_end(ap);
        fputc('\n', g_log); fflush(g_log);
        LeaveCriticalSection(&g_lock);
    }
}

extern "C" BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID) {
    if (reason == DLL_PROCESS_ATTACH) {
        InitializeCriticalSection(&g_lock);
        open_log();
        log_line("[xboxbvhbuilder_shim] attached pid=%lu", GetCurrentProcessId());
    } else if (reason == DLL_PROCESS_DETACH) {
        if (g_log) { fclose(g_log); g_log = nullptr; }
        DeleteCriticalSection(&g_lock);
    }
    return TRUE;
}

extern "C" __declspec(dllexport)
int64_t stub_000(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_000 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_001(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_001 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_002(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_002 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_003(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_003 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_004(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_004 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_005(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_005 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

extern "C" __declspec(dllexport)
int64_t stub_006(int64_t a, int64_t b, int64_t c, int64_t d) {
    log_line("stub_006 0x%llx 0x%llx 0x%llx 0x%llx", a, b, c, d);
    return 0;
}

