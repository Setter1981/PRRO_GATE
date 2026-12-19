/* EXPERIMENT (Windows Vista): two kernel32 functions the gateway's 32-bit old-Windows build
 * imports and Vista does not have. Linked in FRONT of the import libraries, these definitions
 * take the two names, so the program no longer asks Windows for them at start.
 *
 * On a Windows that HAS the function (7 and later) each stand-in finds the real one at its
 * first call and only passes the call on: the regular way. Only where it is missing (Vista)
 * does the fallback run.
 *
 * No <windows.h>: its declarations mark both names as imports, which is what is replaced here.
 */

typedef void *HANDLE;
typedef void *HMODULE;
typedef int BOOL;
typedef unsigned long DWORD;
typedef unsigned char BOOLEAN;

__declspec(dllimport) HMODULE __stdcall GetModuleHandleA(const char *name);
__declspec(dllimport) HMODULE __stdcall LoadLibraryA(const char *name);
__declspec(dllimport) void *__stdcall GetProcAddress(HMODULE module, const char *name);
__declspec(dllimport) DWORD __stdcall GetEnvironmentVariableA(const char *name, char *buf, DWORD size);
__declspec(dllimport) DWORD __stdcall GetLastError(void);
__declspec(dllimport) void __stdcall SetLastError(DWORD code);

/* --- TryAcquireSRWLockExclusive (Windows 7+) ------------------------------------------- */

typedef BOOLEAN(__stdcall *try_acquire_fn)(void *lock);

static try_acquire_fn volatile real_try_acquire;
static volatile long try_acquire_looked;

/* 1 = the fallback has been used at least once (the stress program prints it). */
volatile long prro_vista_shim_fallback_used;

BOOLEAN __stdcall TryAcquireSRWLockExclusive(void *lock)
{
    if (!try_acquire_looked) {
        /* Two threads may both look: they find the same address; the pointer is stored
         * before the mark, so a reader that sees the mark sees the pointer. */
        /* PRRO_VISTA_SHIM_FORCE set (to anything): take the fallback even where Windows has
         * the function - only to try the fallback's code on a PC that is not a Vista. */
        char force[2];
        if (GetEnvironmentVariableA("PRRO_VISTA_SHIM_FORCE", force, sizeof force) == 0
            && GetLastError() == 203 /* ERROR_ENVVAR_NOT_FOUND */) {
            real_try_acquire = (try_acquire_fn)GetProcAddress(
                GetModuleHandleA("kernel32.dll"), "TryAcquireSRWLockExclusive");
        }
        try_acquire_looked = 1;
    }
    if (real_try_acquire) {
        return real_try_acquire(lock);
    }
    /* Vista. An SRW lock is one pointer-sized word; bit 0 means "held". Taking it without
     * waiting is one atomic "set bit 0, tell whether it was clear" - what Windows 7's own
     * function does, and what Vista's AcquireSRWLockExclusive does on its fast path. The
     * other bits (waiters) are left as they are. NOT documented by Microsoft for Vista. */
    prro_vista_shim_fallback_used = 1;
    return (BOOLEAN)((__sync_fetch_and_or((long *)lock, 1L) & 1L) == 0);
}

/* --- WSASocketW: the flag WSA_FLAG_NO_HANDLE_INHERIT (Windows 7 SP1+) ------------------- */
/* Vista refuses a socket asked for with that flag (WSAEINVAL). Rust's standard library then
 * asks again without it and clears the handle's inherit bit by SetHandleInformation; the
 * socket2 crate (tokio's TcpSocket, hyper's connector) does not. This stand-in does for every
 * caller what the standard library does for its own: documented calls only. On a Windows
 * that knows the flag the first call succeeds and nothing else happens. */

typedef unsigned int SOCKET; /* 32-bit build only */
#define INVALID_SOCKET ((SOCKET)~0)
#define WSA_FLAG_NO_HANDLE_INHERIT 0x80
#define HANDLE_FLAG_INHERIT 0x1
#define WSAEINVAL 10022
#define WSAEPROTOTYPE 10041

__declspec(dllimport) BOOL __stdcall SetHandleInformation(HANDLE h, DWORD mask, DWORD flags);

typedef SOCKET(__stdcall *wsa_socket_fn)(int af, int type, int protocol, void *info,
                                         unsigned int group, DWORD flags);

static wsa_socket_fn volatile real_wsa_socket;
static volatile long wsa_socket_looked;
static volatile long wsa_socket_forced;

/* 1 = a socket has been made the fallback way at least once. */
volatile long prro_vista_shim_socket_fallback_used;

SOCKET __stdcall WSASocketW(int af, int type, int protocol, void *info, unsigned int group,
                            DWORD flags)
{
    SOCKET s;
    if (!wsa_socket_looked) {
        char force[2];
        HMODULE ws2 = LoadLibraryA("ws2_32.dll");
        real_wsa_socket = ws2 ? (wsa_socket_fn)GetProcAddress(ws2, "WSASocketW") : 0;
        /* PRRO_VISTA_SHIM_FORCE: behave as on a Vista (see above). */
        wsa_socket_forced = !(GetEnvironmentVariableA("PRRO_VISTA_SHIM_FORCE", force, sizeof force) == 0
                              && GetLastError() == 203);
        wsa_socket_looked = 1;
    }
    if (!real_wsa_socket) {
        SetLastError(WSAEINVAL);
        return INVALID_SOCKET;
    }
    if (!(flags & WSA_FLAG_NO_HANDLE_INHERIT)) {
        return real_wsa_socket(af, type, protocol, info, group, flags);
    }
    if (!wsa_socket_forced) {
        s = real_wsa_socket(af, type, protocol, info, group, flags);
        if (s != INVALID_SOCKET) {
            return s;
        }
        /* WSAGetLastError is GetLastError. */
        if (GetLastError() != WSAEINVAL && GetLastError() != WSAEPROTOTYPE) {
            return INVALID_SOCKET;
        }
    }
    s = real_wsa_socket(af, type, protocol, info, group, flags & ~(DWORD)WSA_FLAG_NO_HANDLE_INHERIT);
    if (s == INVALID_SOCKET) {
        return INVALID_SOCKET;
    }
    /* If this fails the socket is kept: one a child program could inherit is what every
     * program had before the flag existed; refusing it would stop the gateway's network. */
    (void)SetHandleInformation((HANDLE)(unsigned long)s, HANDLE_FLAG_INHERIT, 0);
    prro_vista_shim_socket_fallback_used = 1;
    return s;
}

/* A caller built with a generated import table reaches the function through this pointer
 * (symbol __imp_WSASocketW) instead of by name: give it the same stand-in. */
void *_imp_WSASocketW = (void *)WSASocketW;

/* --- NtCreateFile as the network library (mio) calls it: the AFD helper device ---------- */
/* mio opens \Device\Afd\Mio with the SYNCHRONIZE right alone and then calls
 * SetFileCompletionNotificationModes on it. Vista refuses that call on such a handle
 * (ERROR_ACCESS_DENIED) and accepts it when the handle also has the attribute rights -
 * measured on the site's Vista SP2 by netdiag.c, 2026-12-17 (variants A and C). So on Vista,
 * and only for that device and that request, the two attribute rights are added. Everything
 * else passes through unchanged; on any other Windows nothing is changed at all.
 * Only mio's call comes here (it goes through the pointer below); the standard library's own
 * calls of NtCreateFile go to Windows directly. */

typedef long NTSTATUS;
typedef struct {
    unsigned short Length;
    unsigned short MaximumLength;
    unsigned short *Buffer;
} X_UNICODE_STRING;
typedef struct {
    unsigned long Length;
    HANDLE RootDirectory;
    X_UNICODE_STRING *ObjectName;
    unsigned long Attributes;
    void *SecurityDescriptor;
    void *SecurityQualityOfService;
} X_OBJECT_ATTRIBUTES;

#define X_SYNCHRONIZE 0x00100000UL
#define X_FILE_READ_ATTRIBUTES 0x0080UL
#define X_FILE_WRITE_ATTRIBUTES 0x0100UL

__declspec(dllimport) DWORD __stdcall GetVersion(void);

typedef NTSTATUS(__stdcall *nt_create_file_fn)(HANDLE *file, DWORD access, X_OBJECT_ATTRIBUTES *oa,
                                               void *iosb, void *alloc, DWORD attributes,
                                               DWORD share, DWORD disposition, DWORD options,
                                               void *ea, DWORD ea_length);

static nt_create_file_fn volatile real_nt_create_file;
static volatile long nt_create_file_looked;
static volatile long afd_rights_needed;

/* 1 = the rights have been added at least once. */
volatile long prro_vista_shim_afd_rights_added;

static int is_afd_device(const X_OBJECT_ATTRIBUTES *oa)
{
    static const char prefix[] = "\\Device\\Afd";
    unsigned i;
    if (!oa || !oa->ObjectName || !oa->ObjectName->Buffer
        || oa->ObjectName->Length < (sizeof prefix - 1) * 2) {
        return 0;
    }
    for (i = 0; i < sizeof prefix - 1; i++) {
        if (oa->ObjectName->Buffer[i] != (unsigned short)prefix[i]) {
            return 0;
        }
    }
    return 1;
}

static NTSTATUS __stdcall shim_nt_create_file(HANDLE *file, DWORD access, X_OBJECT_ATTRIBUTES *oa,
                                              void *iosb, void *alloc, DWORD attributes,
                                              DWORD share, DWORD disposition, DWORD options,
                                              void *ea, DWORD ea_length)
{
    if (!nt_create_file_looked) {
        char force[2];
        DWORD v = GetVersion();
        real_nt_create_file =
            (nt_create_file_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtCreateFile");
        /* Windows 6.0 = Vista / Server 2008. PRRO_VISTA_SHIM_FORCE: behave as on a Vista. */
        afd_rights_needed = ((v & 0xff) == 6 && ((v >> 8) & 0xff) == 0)
                            || !(GetEnvironmentVariableA("PRRO_VISTA_SHIM_FORCE", force, sizeof force) == 0
                                 && GetLastError() == 203);
        nt_create_file_looked = 1;
    }
    if (!real_nt_create_file) {
        return (NTSTATUS)0xC0000002L; /* STATUS_NOT_IMPLEMENTED */
    }
    if (afd_rights_needed && access == X_SYNCHRONIZE && is_afd_device(oa)) {
        access |= X_FILE_READ_ATTRIBUTES | X_FILE_WRITE_ATTRIBUTES;
        prro_vista_shim_afd_rights_added = 1;
    }
    return real_nt_create_file(file, access, oa, iosb, alloc, attributes, share, disposition,
                               options, ea, ea_length);
}

void *_imp_NtCreateFile = (void *)shim_nt_create_file;

/* --- FindFirstFileExW: the level FindExInfoBasic (Windows 7+) -------------------------- */
/* Rust's standard library lists a folder (std::fs::read_dir) by FindFirstFileExW with the
 * information level FindExInfoBasic. Vista does not know that level and answers
 * ERROR_INVALID_PARAMETER (87) - seen on the site's Vista SP2, 2026-12-18: the mirror could not
 * list the recorder's folder. The level FindExInfoStandard fills the same structure (plus the
 * short 8.3 name, which nobody reads), so on that answer the call is made again with it; the
 * flag FIND_FIRST_EX_LARGE_FETCH (Windows 7+ too) is dropped. On a Windows that knows the level
 * the first call succeeds and nothing else happens. Documented calls only. */

#define X_INVALID_HANDLE_VALUE ((HANDLE)(long)-1)
#define X_FIND_EX_INFO_STANDARD 0
#define X_FIND_EX_INFO_BASIC 1
#define X_FIND_FIRST_EX_LARGE_FETCH 0x2UL
#define X_ERROR_INVALID_PARAMETER 87
#define X_ERROR_CALL_NOT_IMPLEMENTED 120

typedef HANDLE(__stdcall *find_first_fn)(const unsigned short *name, int level, void *data,
                                         int search_op, void *filter, DWORD flags);

static find_first_fn volatile real_find_first;
static volatile long find_first_looked;
static volatile long find_first_forced;

/* 1 = a folder has been listed the fallback way at least once. */
volatile long prro_vista_shim_find_fallback_used;

HANDLE __stdcall FindFirstFileExW(const unsigned short *name, int level, void *data,
                                  int search_op, void *filter, DWORD flags)
{
    HANDLE h;
    if (!find_first_looked) {
        char force[2];
        real_find_first = (find_first_fn)GetProcAddress(GetModuleHandleA("kernel32.dll"),
                                                        "FindFirstFileExW");
        /* PRRO_VISTA_SHIM_FORCE: behave as on a Vista (see above). */
        find_first_forced = !(GetEnvironmentVariableA("PRRO_VISTA_SHIM_FORCE", force, sizeof force) == 0
                              && GetLastError() == 203);
        find_first_looked = 1;
    }
    if (!real_find_first) {
        SetLastError(X_ERROR_CALL_NOT_IMPLEMENTED);
        return X_INVALID_HANDLE_VALUE;
    }
    if (level != X_FIND_EX_INFO_BASIC && !(flags & X_FIND_FIRST_EX_LARGE_FETCH)) {
        return real_find_first(name, level, data, search_op, filter, flags);
    }
    if (!find_first_forced) {
        h = real_find_first(name, level, data, search_op, filter, flags);
        if (h != X_INVALID_HANDLE_VALUE || GetLastError() != X_ERROR_INVALID_PARAMETER) {
            return h;
        }
    }
    prro_vista_shim_find_fallback_used = 1;
    return real_find_first(name, level == X_FIND_EX_INFO_BASIC ? X_FIND_EX_INFO_STANDARD : level,
                           data, search_op, filter, flags & ~X_FIND_FIRST_EX_LARGE_FETCH);
}

void *_imp_FindFirstFileExW = (void *)FindFirstFileExW;

/* --- K32GetProcessMemoryInfo (Windows 7+; psapi.dll's GetProcessMemoryInfo before) ----- */

typedef BOOL(__stdcall *memory_info_fn)(HANDLE process, void *counters, DWORD cb);

static memory_info_fn volatile real_memory_info;
static volatile long memory_info_looked;

BOOL __stdcall K32GetProcessMemoryInfo(HANDLE process, void *counters, DWORD cb)
{
    if (!memory_info_looked) {
        memory_info_fn f = (memory_info_fn)GetProcAddress(GetModuleHandleA("kernel32.dll"),
                                                          "K32GetProcessMemoryInfo");
        if (!f) {
            HMODULE psapi = LoadLibraryA("psapi.dll");
            if (psapi) {
                f = (memory_info_fn)GetProcAddress(psapi, "GetProcessMemoryInfo");
            }
        }
        real_memory_info = f;
        memory_info_looked = 1;
    }
    /* 0 = "could not read": the caller shows no figure. */
    return real_memory_info ? real_memory_info(process, counters, cb) : 0;
}
