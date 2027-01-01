/* Independent Snap7 server fixture. The reference library owns every wire byte. */
#if defined(__linux__)
#define _GNU_SOURCE
#endif
#include "snap7.h"
#include <dlfcn.h>
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static volatile sig_atomic_t stopping = 0;
static unsigned char memory[4096];
/* Each independent window contains exactly one DWORD more than a reply
   with 240, 480 or 960 octets can return without splitting a scalar. */
static const struct { unsigned first; unsigned last; } windows[] = {
    {1024, 1244}, {1408, 1868}, {2048, 2988}
};

static void stop_requested(int signal_number) {
    (void)signal_number;
    stopping = 1;
}

static void S7API event(void *unused, PSrvEvent fact, int bytes) {
    (void)unused;
    (void)bytes;
    /* Each successful read in this independent window advances the last DWORD
       from 65535 to 65536 or back. Neither complete image contains zero. */
    if (fact->EvtCode == evcDataRead && fact->EvtRetCode == 0 && fact->EvtParam2 == 1) {
        const unsigned start = fact->EvtParam3;
        if (start == 3500) printf("ALIAS %u %u\n", start, fact->EvtParam4);
        for (size_t i = 0; i < sizeof(windows) / sizeof(windows[0]); ++i) {
            const unsigned last = windows[i].last;
            if (start < windows[i].first || start >= last + 4) continue;
            unsigned char next[4] = {0, 1, 0, 0};
            if (memory[last + 1] != 0) {
                next[1] = 0;
                next[2] = next[3] = 0xff;
            }
            memcpy(memory + last, next, sizeof(next));
            printf("DYNAMIC %u %u\n", start, fact->EvtParam4);
        }
    }
    if (fact->EvtCode == evcDataRead || fact->EvtCode == evcDataWrite || fact->EvtCode == evcNegotiatePDU) {
        printf("EVENT %u %u %u %u %u %u\n", fact->EvtCode, fact->EvtRetCode,
            fact->EvtParam1, fact->EvtParam2, fact->EvtParam3, fact->EvtParam4);
        fflush(stdout);
    }
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    char *end = NULL;
    long requested = strtol(argv[1], &end, 10);
    if (!end || *end || requested < 1024 || requested > 65535) return 3;
    word port = (word)requested;
    signal(SIGTERM, stop_requested);
    signal(SIGINT, stop_requested);
    signal(SIGPIPE, SIG_IGN);
    /* Fixed independent native memory vectors; big-endian integer/REAL and true bit. */
    memory[0] = 0x12; memory[1] = 0x34;
    memory[4] = 0x41; memory[5] = 0x48; /* REAL 12.5 */
    memory[8] = 0x08; /* DB1.DBX8.3 */
    const unsigned char dt[] = {0x10, 0x09, 0x29, 0x10, 0x54, 0x21, 0x12, 0x34};
    const unsigned char dtl[] = {0x07, 0xea, 10, 14, 4, 15, 6, 7, 0x07, 0x5b, 0xcd, 0x15};
    memcpy(memory + 16, dt, sizeof(dt));
    memcpy(memory + 32, dtl, sizeof(dtl));
    memory[64] = 254; memory[65] = 3; memcpy(memory + 66, "abc", 3);
    memory[512] = 0; memory[513] = 254; memory[514] = 0; memory[515] = 2;
    memory[516] = 0xd8; memory[517] = 0x3d; memory[518] = 0xde; memory[519] = 0;
    for (size_t i = 0; i < sizeof(windows) / sizeof(windows[0]); ++i) {
        memory[windows[i].last + 2] = memory[windows[i].last + 3] = 0xff;
    }
    memory[3500] = 0x12; memory[3501] = 0x34;
    S7Object server = Srv_Create();
    if (!server) return 4;
    if (Srv_SetParam(server, p_u16_LocalPort, &port) ||
        Srv_RegisterArea(server, srvAreaDB, 1, memory, sizeof(memory)) ||
        Srv_SetEventsCallback(server, event, NULL) ||
        Srv_StartTo(server, "127.0.0.1")) {
        Srv_Destroy(&server);
        return 5;
    }
    Dl_info identity;
    if (!dladdr((const void *)Srv_Create, &identity) || !identity.dli_fname) {
        Srv_Stop(server);
        Srv_Destroy(&server);
        return 7;
    }
    printf("NATIVE_IDENTITY Snap7 image=%s\n", identity.dli_fname);
    printf("READY %u\n", port);
    fflush(stdout);
    struct pollfd supervisor = { .fd = STDIN_FILENO, .events = POLLIN };
    while (!stopping) {
        const int observed = poll(&supervisor, 1, 100);
        if (observed < 0 && errno != EINTR) {
            Srv_Stop(server);
            Srv_Destroy(&server);
            return 8;
        }
        if (observed <= 0) {
            continue;
        }
        char command[16];
        if (!fgets(command, sizeof(command), stdin) || strcmp(command, "stop\n") == 0) {
            stopping = 1;
        }
    }
    if (Srv_Stop(server)) return 6;
    Srv_Destroy(&server);
    printf("FINAL ");
    for (unsigned int index = 0; index < sizeof(memory); index++) printf("%02x", memory[index]);
    printf("\nNATIVE_TERMINAL server_stopped=true\n");
    return EXIT_SUCCESS;
}
