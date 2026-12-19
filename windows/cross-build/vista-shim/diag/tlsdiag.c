/* DIAGNOSTIC (Windows Vista): why can the gateway not open a protected connection to the tax
 * service's TEST server? Step by step: the name, the plain connection, and whether Windows'
 * list of trusted roots holds the two roots that server's certificate leads to (Let's Encrypt:
 * ISRG Root X1, ISRG Root X2). Sends nothing but a connection; reads the lists, changes nothing.
 *
 *   i686-w64-mingw32-gcc -O1 -Wall -static tlsdiag.c -o tlsdiag.exe -lws2_32 -lcrypt32
 */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <wincrypt.h>
#include <stdio.h>

#define HOST "cabinet.tax.gov.ua"
#define PORT "9443"

static const struct {
    const char *name;
    BYTE sha1[20];
} ROOTS[] = {
    {"ISRG Root X1",
     {0xCA, 0xBD, 0x2A, 0x79, 0xA1, 0x07, 0x6A, 0x31, 0xF2, 0x1D,
      0x25, 0x36, 0x35, 0xCB, 0x03, 0x9D, 0x43, 0x29, 0xA5, 0xE8}},
    {"ISRG Root X2",
     {0xBD, 0xB1, 0xB9, 0x3C, 0xD5, 0x97, 0x8D, 0x45, 0xC6, 0x26,
      0x14, 0x55, 0xF8, 0xDB, 0x95, 0xC7, 0x5A, 0xD1, 0x53, 0xAF}},
};

static void look(const char *title, HCERTSTORE store)
{
    PCCERT_CONTEXT c = NULL;
    unsigned count = 0, i;
    if (!store) {
        printf("  FAIL  %s: cannot be opened, error %lu\n", title, (unsigned long)GetLastError());
        return;
    }
    while ((c = CertEnumCertificatesInStore(store, c)) != NULL) {
        count++;
    }
    printf("  %s: %u certificate(s)\n", title, count);
    for (i = 0; i < sizeof ROOTS / sizeof ROOTS[0]; i++) {
        CRYPT_HASH_BLOB blob;
        blob.cbData = 20;
        blob.pbData = (BYTE *)ROOTS[i].sha1;
        c = CertFindCertificateInStore(store, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0,
                                       CERT_FIND_SHA1_HASH, &blob, NULL);
        printf("        %s: %s\n", ROOTS[i].name, c ? "PRESENT" : "absent");
        if (c) {
            CertFreeCertificateContext(c);
        }
    }
    CertCloseStore(store, 0);
}

int main(void)
{
    WSADATA wsa;
    struct addrinfo hints, *res = NULL, *a;
    int rc;
    OSVERSIONINFOA v;

    setvbuf(stdout, NULL, _IONBF, 0);
    memset(&v, 0, sizeof v);
    v.dwOSVersionInfoSize = sizeof v;
    GetVersionExA(&v);
    printf("Windows %lu.%lu build %lu %s\n", (unsigned long)v.dwMajorVersion,
           (unsigned long)v.dwMinorVersion, (unsigned long)v.dwBuildNumber, v.szCSDVersion);
    WSAStartup(MAKEWORD(2, 2), &wsa);

    printf("== 1. the name " HOST "\n");
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    rc = getaddrinfo(HOST, PORT, &hints, &res);
    if (rc != 0) {
        printf("  FAIL  the name is not found, error %d\n", rc);
    } else {
        printf("== 2. a plain connection to port " PORT "\n");
        for (a = res; a; a = a->ai_next) {
            char text[64] = "?";
            DWORD text_len = sizeof text, started;
            SOCKET s;
            WSAAddressToStringA(a->ai_addr, (DWORD)a->ai_addrlen, NULL, text, &text_len);
            s = socket(a->ai_family, a->ai_socktype, a->ai_protocol);
            started = GetTickCount();
            if (s != INVALID_SOCKET && connect(s, a->ai_addr, (int)a->ai_addrlen) == 0) {
                printf("  ok    %s  connected in %lu ms\n", text, (unsigned long)(GetTickCount() - started));
            } else {
                printf("  FAIL  %s  error %d after %lu ms\n", text, WSAGetLastError(),
                       (unsigned long)(GetTickCount() - started));
            }
            if (s != INVALID_SOCKET) {
                closesocket(s);
            }
        }
        freeaddrinfo(res);
    }

    printf("== 3. Windows' lists of trusted roots\n");
    look("this user's view (what the gateway reads)", CertOpenSystemStoreA(0, "ROOT"));
    look("the computer's own list",
         CertOpenStore(CERT_STORE_PROV_SYSTEM_A, 0, 0,
                       CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_READONLY_FLAG, "ROOT"));
    look("the computer's third-party list",
         CertOpenStore(CERT_STORE_PROV_SYSTEM_A, 0, 0,
                       CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_READONLY_FLAG, "AuthRoot"));
    printf("== done\n");
    return 0;
}
