/* DIAGNOSTIC (Windows Vista): does, one call at a time, what the gateway's network library
 * (mio) does to wait for events on a socket, and prints the result of each call. Talks to
 * nothing but 127.0.0.1, writes nothing, installs nothing.
 *
 *   i686-w64-mingw32-gcc -O1 -Wall netdiag.c -o netdiag.exe -lws2_32 -lntdll
 */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <winternl.h>
#include <stdio.h>

#ifndef SIO_BASE_HANDLE
#define SIO_BASE_HANDLE 0x48000022
#endif
#define X_SIO_BSP_HANDLE 0x4800001B
#define X_SIO_BSP_HANDLE_SELECT 0x4800001C
#define X_SIO_BSP_HANDLE_POLL 0x4800001D
#define X_WSA_FLAG_NO_HANDLE_INHERIT 0x80
#define X_FILE_SKIP_SET_EVENT_ON_HANDLE 0x2
#define X_IOCTL_AFD_POLL 0x00012024
#define X_STATUS_PENDING ((NTSTATUS)0x00000103)

#define AFD_POLL_RECEIVE 0x0001
#define AFD_POLL_DISCONNECT 0x0008
#define AFD_POLL_ABORT 0x0010
#define AFD_POLL_ACCEPT 0x0080
#define AFD_POLL_CONNECT_FAIL 0x0100

typedef struct {
    HANDLE Handle;
    ULONG Events;
    NTSTATUS Status;
} X_AFD_POLL_HANDLE_INFO;

typedef struct {
    LARGE_INTEGER Timeout;
    ULONG NumberOfHandles;
    ULONG Exclusive;
    X_AFD_POLL_HANDLE_INFO Handles[1];
} X_AFD_POLL_INFO;

static void line(const char *what, int ok, DWORD err)
{
    if (ok) {
        printf("  ok    %s\n", what);
    } else {
        printf("  FAIL  %s  error %lu\n", what, (unsigned long)err);
    }
    fflush(stdout);
}

/* Opens the AFD helper device under `name` with `access`; INVALID_HANDLE_VALUE if refused. */
static HANDLE open_afd(const wchar_t *name, ACCESS_MASK access, const char *label)
{
    HANDLE h = INVALID_HANDLE_VALUE;
    IO_STATUS_BLOCK iosb;
    UNICODE_STRING us;
    OBJECT_ATTRIBUTES oa;
    NTSTATUS st;
    char what[160];

    us.Length = (USHORT)(wcslen(name) * sizeof(wchar_t));
    us.MaximumLength = us.Length;
    us.Buffer = (PWSTR)name;
    memset(&oa, 0, sizeof oa);
    oa.Length = sizeof oa;
    oa.ObjectName = &us;
    memset(&iosb, 0, sizeof iosb);
    st = NtCreateFile(&h, access, &oa, &iosb, NULL, 0, FILE_SHARE_READ | FILE_SHARE_WRITE,
                      FILE_OPEN, 0, NULL, 0);
    snprintf(what, sizeof what, "open the helper device, %s (status 0x%08lx)", label,
             (unsigned long)st);
    line(what, st == 0, RtlNtStatusToDosError(st));
    return st == 0 ? h : INVALID_HANDLE_VALUE;
}

/* One variant of what mio's Afd::new does. Returns the handle if it can be used for a poll
 * (opened and attached to the port), else INVALID_HANDLE_VALUE. */
static HANDLE variant(const char *title, const wchar_t *name, ACCESS_MASK access, int modes_first,
                      HANDLE port, ULONG_PTR key)
{
    HANDLE afd;
    BOOL attached, modes;
    printf("-- %s\n", title);
    afd = open_afd(name, access, title);
    if (afd == INVALID_HANDLE_VALUE) {
        return afd;
    }
    if (modes_first) {
        modes = SetFileCompletionNotificationModes(afd, X_FILE_SKIP_SET_EVENT_ON_HANDLE);
        line("SetFileCompletionNotificationModes (before the port)", modes, GetLastError());
    }
    attached = CreateIoCompletionPort(afd, port, key, 0) != NULL;
    line("CreateIoCompletionPort: attach the helper device to the port", attached, GetLastError());
    if (!modes_first) {
        modes = SetFileCompletionNotificationModes(afd, X_FILE_SKIP_SET_EVENT_ON_HANDLE);
        line("SetFileCompletionNotificationModes (after the port)", modes, GetLastError());
    }
    if (!attached) {
        CloseHandle(afd);
        return INVALID_HANDLE_VALUE;
    }
    return afd;
}

static SOCKET base_of(SOCKET s)
{
    static const struct {
        DWORD code;
        const char *name;
    } tries[] = {
        {SIO_BASE_HANDLE, "WSAIoctl SIO_BASE_HANDLE"},
        {X_SIO_BSP_HANDLE_SELECT, "WSAIoctl SIO_BSP_HANDLE_SELECT"},
        {X_SIO_BSP_HANDLE_POLL, "WSAIoctl SIO_BSP_HANDLE_POLL"},
        {X_SIO_BSP_HANDLE, "WSAIoctl SIO_BSP_HANDLE"},
    };
    SOCKET found = INVALID_SOCKET;
    unsigned i;
    for (i = 0; i < sizeof tries / sizeof tries[0]; i++) {
        SOCKET base = INVALID_SOCKET;
        DWORD bytes = 0;
        int rc = WSAIoctl(s, tries[i].code, NULL, 0, (char *)&base, sizeof base, &bytes, NULL, NULL);
        line(tries[i].name, rc == 0, (DWORD)WSAGetLastError());
        if (rc == 0 && found == INVALID_SOCKET) {
            found = base;
            printf("        base socket %s the socket itself\n", base == s ? "IS" : "is NOT");
        }
    }
    return found;
}

int main(void)
{
    WSADATA wsa;
    SOCKET s, listener, base, client;
    struct sockaddr_in addr;
    int len = sizeof addr, one = 1;
    u_long nonblocking = 1;
    HANDLE port, afd, a;
    OSVERSIONINFOA v;

    setvbuf(stdout, NULL, _IONBF, 0);
    memset(&v, 0, sizeof v);
    v.dwOSVersionInfoSize = sizeof v;
    GetVersionExA(&v);
    printf("Windows %lu.%lu build %lu %s\n", (unsigned long)v.dwMajorVersion,
           (unsigned long)v.dwMinorVersion, (unsigned long)v.dwBuildNumber, v.szCSDVersion);

    printf("== 1. sockets\n");
    line("WSAStartup 2.2", WSAStartup(MAKEWORD(2, 2), &wsa) == 0, (DWORD)WSAGetLastError());
    s = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0,
                   WSA_FLAG_OVERLAPPED | X_WSA_FLAG_NO_HANDLE_INHERIT);
    line("a socket WITH the no-inherit flag (Windows 7 SP1+; a FAIL 10022 is expected on Vista)",
         s != INVALID_SOCKET, (DWORD)WSAGetLastError());
    if (s != INVALID_SOCKET) {
        closesocket(s);
    }
    listener = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0, WSA_FLAG_OVERLAPPED);
    line("a socket without the flag", listener != INVALID_SOCKET, (DWORD)WSAGetLastError());
    line("SetHandleInformation: no inherit", SetHandleInformation((HANDLE)listener, HANDLE_FLAG_INHERIT, 0),
         GetLastError());
    line("ioctlsocket FIONBIO", ioctlsocket(listener, FIONBIO, &nonblocking) == 0, (DWORD)WSAGetLastError());
    line("setsockopt SO_REUSEADDR",
         setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, (const char *)&one, sizeof one) == 0,
         (DWORD)WSAGetLastError());
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;
    line("bind 127.0.0.1, any free port", bind(listener, (struct sockaddr *)&addr, sizeof addr) == 0,
         (DWORD)WSAGetLastError());
    line("listen", listen(listener, 1024) == 0, (DWORD)WSAGetLastError());
    line("getsockname", getsockname(listener, (struct sockaddr *)&addr, &len) == 0, (DWORD)WSAGetLastError());
    printf("        port %u\n", (unsigned)ntohs(addr.sin_port));

    printf("== 2. the base socket\n");
    base = base_of(listener);
    if (base == INVALID_SOCKET) {
        printf("        none of the four answered: the socket itself is used below\n");
        base = listener;
    }

    printf("== 3. the completion port\n");
    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    line("CreateIoCompletionPort: a new port", port != NULL, GetLastError());

    printf("== 4. the helper device, as the library does it and four other ways\n");
    afd = variant("A: as the library does (\\Device\\Afd\\Mio, SYNCHRONIZE)", L"\\Device\\Afd\\Mio",
                  SYNCHRONIZE, 0, port, 2);
    a = variant("B: the same, the modes call BEFORE the port", L"\\Device\\Afd\\Mio", SYNCHRONIZE, 1,
                port, 4);
    if (afd == INVALID_HANDLE_VALUE) {
        afd = a;
    }
    a = variant("C: with read/write attribute rights", L"\\Device\\Afd\\Mio",
                SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, 0, port, 6);
    if (afd == INVALID_HANDLE_VALUE) {
        afd = a;
    }
    a = variant("D: with generic read/write rights", L"\\Device\\Afd\\Mio",
                SYNCHRONIZE | GENERIC_READ | GENERIC_WRITE, 0, port, 8);
    if (afd == INVALID_HANDLE_VALUE) {
        afd = a;
    }
    a = variant("E: the plain name \\Device\\Afd, SYNCHRONIZE", L"\\Device\\Afd", SYNCHRONIZE, 0, port, 10);
    if (afd == INVALID_HANDLE_VALUE) {
        afd = a;
    }

    printf("== 5. wait for a connection through the helper device\n");
    if (afd == INVALID_HANDLE_VALUE) {
        printf("  FAIL  no variant gave a usable helper device: nothing to wait with\n");
        return 1;
    } else {
        static X_AFD_POLL_INFO info;
        static IO_STATUS_BLOCK iosb;
        static OVERLAPPED_ENTRY entries[8];
        ULONG got = 0;
        NTSTATUS st;
        BOOL ok;
        char what[160];

        memset(&info, 0, sizeof info);
        info.Timeout.QuadPart = 0x7fffffffffffffffLL;
        info.NumberOfHandles = 1;
        info.Exclusive = 0;
        info.Handles[0].Handle = (HANDLE)base;
        info.Handles[0].Events =
            AFD_POLL_RECEIVE | AFD_POLL_DISCONNECT | AFD_POLL_ABORT | AFD_POLL_ACCEPT | AFD_POLL_CONNECT_FAIL;
        info.Handles[0].Status = 0;
        memset(&iosb, 0, sizeof iosb);
        iosb.Status = X_STATUS_PENDING;
        st = NtDeviceIoControlFile(afd, NULL, NULL, &iosb, &iosb, X_IOCTL_AFD_POLL, &info, sizeof info,
                                   &info, sizeof info);
        snprintf(what, sizeof what, "ask the device to tell when somebody connects (status 0x%08lx)",
                 (unsigned long)st);
        line(what, st == X_STATUS_PENDING || st == 0, RtlNtStatusToDosError(st));

        client = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        line("a client socket", client != INVALID_SOCKET, (DWORD)WSAGetLastError());
        line("the client connects to the listener",
             connect(client, (struct sockaddr *)&addr, sizeof addr) == 0, (DWORD)WSAGetLastError());

        ok = GetQueuedCompletionStatusEx(port, entries, 8, &got, 3000, FALSE);
        line("GetQueuedCompletionStatusEx: the port reports within 3 seconds", ok, GetLastError());
        if (ok) {
            printf("        %lu event(s); the first: key %lu, device status 0x%08lx, events 0x%04lx\n",
                   (unsigned long)got, (unsigned long)entries[0].lpCompletionKey,
                   (unsigned long)iosb.Status, (unsigned long)info.Handles[0].Events);
            line("the event says a connection is waiting (ACCEPT)",
                 (info.Handles[0].Events & AFD_POLL_ACCEPT) != 0, 0);
        }
        s = accept(listener, NULL, NULL);
        line("accept", s != INVALID_SOCKET, (DWORD)WSAGetLastError());
    }
    printf("== done\n");
    return 0;
}
