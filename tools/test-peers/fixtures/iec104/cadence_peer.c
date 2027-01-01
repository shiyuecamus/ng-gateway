/* Independent controlled stations for disposable IEC 104 capacity measurements. */
#define _POSIX_C_SOURCE 200809L
#include "cs104_slave.h"
#include "hal_thread.h"
#include <errno.h>
#include <inttypes.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

enum { CHANNELS = 10, POINTS = 1000, SERIES = 50 };

struct station {
    unsigned index;
    CS104_Slave server;
    IMasterConnection connection;
    unsigned opened;
    unsigned started;
    unsigned sent;
    unsigned requests;
};

static struct station stations[CHANNELS];
static volatile sig_atomic_t running = 1;
static bool failed;
static FILE* evidence;
static FILE* commands;
/* Diagnostics only: retain incoming S-frames and the station's most recent
 * sleep interval in memory. No extra ticks, sends or waits are introduced. */
static uint8_t supervisory[50000][35];
static size_t receipts;
static uint64_t sleep_start, sleep_end;

static void stop(int sig) { (void)sig; running = 0; }

static uint64_t now_ns(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t) != 0) { failed = true; return 0; }
    return UINT64_C(1000000000) * (uint64_t)t.tv_sec + (uint64_t)t.tv_nsec;
}

static int number(const char* arg)
{
    char *end = NULL;
    errno = 0;
    long value = strtol(arg, &end, 10);
    return !errno && arg != end && !*end && value > 0 && value <= 65535 ? (int)value : -1;
}

static void event(void* data, IMasterConnection owner, CS104_PeerConnectionEvent kind)
{
    struct station* s = data;
    if (kind == CS104_CON_EVENT_CONNECTION_OPENED) s->opened++;
    if (kind == CS104_CON_EVENT_ACTIVATED) {
        s->connection = owner;
        s->started++;
        printf("active %u %u\n", s->index, s->started);
        fflush(stdout);
    }
    if ((kind == CS104_CON_EVENT_CONNECTION_CLOSED || kind == CS104_CON_EVENT_DEACTIVATED)
        && s->connection == owner) s->connection = NULL;
}

/* Additional receipt stream for the only commissioned loopback setpoint.
 * The sent-frame watermark orders both directions against the telemetry file,
 * even when multiple callbacks share the same monotonic timestamp. */
static void control_frame(struct station* s, const uint8_t* msg, int len, bool send)
{
    if (!commands || s->index != 0 || len != 18 || msg[6] != C_SE_NB_1) {
        failed = true;
        return;
    }
    uint8_t header[14];
    uint64_t at = now_ns();
    for (int i = 0; i < 8; ++i) header[i] = (uint8_t)(at >> (8 * i));
    for (int i = 0; i < 4; ++i) header[i + 8] = (uint8_t)(s->sent >> (8 * i));
    header[12] = (uint8_t)s->index;
    header[13] = send ? 1 : 0;
    if (fwrite(header, 1, sizeof(header), commands) != sizeof(header)
        || fwrite(msg, 1, (size_t)len, commands) != (size_t)len) failed = true;
}

/* This synthetic peer has no actuator. Only the registered CA, IOA and
 * direct scaled setpoint are eligible for an independent protocol reply. */
static bool acknowledge(void* context, IMasterConnection connection, CS101_ASDU asdu)
{
    struct station* s = context;
    bool valid = s == &stations[0] && s->connection == connection
        && CS101_ASDU_getCA(asdu) == 100 && CS101_ASDU_getOA(asdu) == 0
        && CS101_ASDU_getTypeID(asdu) == C_SE_NB_1 && CS101_ASDU_getNumberOfElements(asdu) == 1
        && CS101_ASDU_getCOT(asdu) == CS101_COT_ACTIVATION
        && !CS101_ASDU_isTest(asdu) && !CS101_ASDU_isNegative(asdu);
    InformationObject point = valid ? CS101_ASDU_getElement(asdu, 0) : NULL;
    valid = point && InformationObject_getObjectAddress(point) == 65001
        && !SetpointCommandScaled_isSelect((SetpointCommandScaled)point)
        && SetpointCommandScaled_getQL((SetpointCommandScaled)point) == 0;
    if (point) InformationObject_destroy(point);
    if (!valid || !IMasterConnection_sendACT_CON(connection, asdu, false)
        || !IMasterConnection_sendACT_TERM(connection, asdu)) failed = true;
    return true;
}

/* The transmit callback precedes the socket write. The separate host trace is
 * mandatory: a callback alone proves neither delivery nor publication. */
static void frame(void* data, IMasterConnection owner, uint8_t* msg, int len, bool send)
{
    (void)owner;
    struct station* s = data;
    if (len < 6 || len > 255 || msg[0] != 0x68 || msg[1] != len - 2) {
        failed = true;
        return;
    }
    if (msg[2] & 1) {
        if (evidence && !send && (msg[2] & 3) == 1) {
            if (len != 6 || receipts == sizeof(supervisory) / sizeof(supervisory[0])) {
                failed = true;
                return;
            }
            uint64_t at = now_ns();
            uint8_t* row = supervisory[receipts++];
            for (int i = 0; i < 8; ++i) {
                row[i] = (uint8_t)(at >> (8 * i));
                row[8 + i] = (uint8_t)(sleep_start >> (8 * i));
                row[16 + i] = (uint8_t)(sleep_end >> (8 * i));
            }
            for (int i = 0; i < 4; ++i) row[24 + i] = (uint8_t)(s->sent >> (8 * i));
            row[28] = (uint8_t)s->index;
            for (int i = 0; i < 6; ++i) row[29 + i] = msg[i];
        }
        return;
    }
    if (!send || len < 7 || msg[6] != M_ME_NB_1) {
        if (!send) s->requests++;
        control_frame(s, msg, len, send);
        return;
    }
    uint64_t at = now_ns();
    uint8_t header[10];
    for (int i = 0; i < 8; ++i) header[i] = (uint8_t)(at >> (8 * i));
    header[8] = (uint8_t)s->index;
    header[9] = (uint8_t)len;
    if (evidence == NULL || fwrite(header, 1, sizeof(header), evidence) != sizeof(header) ||
        fwrite(msg, 1, (size_t)len, evidence) != (size_t)len) failed = true;
    s->sent++;
}

static bool issue(struct station* s, int device, int first, unsigned turn)
{
    if (!s->connection) return false;
    CS101_ASDU packet = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(s->server),
        true, CS101_COT_SPONTANEOUS, 0, 100 + device, false, false);
    if (!packet) return false;
    bool ok = true;
    MeasuredValueScaled value = NULL;
    for (int n = first; n < first + SERIES; ++n) {
        /* Every coordinate has a different trajectory within its channel. */
        int raw = (int)((s->index * 10007u + device * 1000u + (unsigned)n + turn * 127u) % 32749u);
        value = MeasuredValueScaled_create(value, n + 1, raw, IEC60870_QUALITY_GOOD);
        if (!value || !CS101_ASDU_addInformationObject(packet, (InformationObject)value)) {
            ok = false;
            break;
        }
    }
    if (value) MeasuredValueScaled_destroy(value);
    if (ok) ok = IMasterConnection_sendASDU(s->connection, packet);
    CS101_ASDU_destroy(packet);
    return ok;
}

static void tick(int count)
{
    for (int i = 0; i < count; ++i) CS104_Slave_tick(stations[i].server);
}

/* lib60870 2.4.1 advances at most one queued high-priority ASDU per
 * threadless tick. Stop pumping immediately on a full send window, on
 * cancellation, or after one device quantum. Never enqueue the next round
 * early and never count an enqueue as an actual frame. */
static void advance_pending(int count, unsigned target)
{
    for (unsigned step = 0; running && !failed && step < POINTS / SERIES; ++step) {
        unsigned before = 0;
        for (int i = 0; i < count; ++i) before += stations[i].sent;
        if (before >= target * (unsigned)count) break;
        tick(count);
        unsigned after = 0;
        for (int i = 0; i < count; ++i) after += stations[i].sent;
        if (after == before) break;
    }
}

static uint64_t read_schedule(void)
{
    FILE* input = fopen("cadence-start", "r");
    if (!input) { if (errno != ENOENT) failed = true; return 0; }
    uint64_t start = 0;
    if (fscanf(input, "%" SCNu64, &start) != 1 || start <= now_ns()) failed = true;
    if (fclose(input) != 0) failed = true;
    return start;
}

int main(int argc, char** argv)
{
    if (argc != 3 && argc != CHANNELS + 2 && argc != CHANNELS / 2 + 2) return 2;
    int ms = number(argv[2]);
    bool smoke = argc == 3;
    if (smoke ? ms != 1 : (ms != 100 && ms != 1000)) return 2;
    int count = smoke ? 1 : argc - 2;
    signal(SIGINT, stop);
    signal(SIGTERM, stop);
    if (!smoke) {
        evidence = fopen("station.bin", "wbx");
        if (!evidence) return 3;
        commands = fopen("commands.bin", "wbx");
        if (!commands) { fclose(evidence); return 3; }
    }
    for (int i = 0; i < count; ++i) {
        int port = number(argv[i == 0 ? 1 : i + 2]);
        struct station* s = &stations[i];
        s->index = (unsigned)i;
        if (port < 1 || (s->server = CS104_Slave_create(8, 512)) == NULL) { failed = true; break; }
        CS104_Slave_setLocalAddress(s->server, "127.0.0.1");
        CS104_Slave_setLocalPort(s->server, port);
        CS104_Slave_setMaxOpenConnections(s->server, 1);
        CS104_Slave_setConnectionEventHandler(s->server, event, s);
        CS104_Slave_setRawMessageHandler(s->server, frame, s);
        if (!smoke) CS104_Slave_setASDUHandler(s->server, acknowledge, s);
        CS104_Slave_startThreadless(s->server);
        if (!CS104_Slave_isRunning(s->server)) { failed = true; break; }
    }
    if (!failed) { puts("ready"); fflush(stdout); }
    uint64_t start = 0;
    uint64_t interval = (uint64_t)ms * 1000000u;
    unsigned turns = 25000u / (unsigned)ms;
    unsigned turn = 0;
    int devices = ms == 1000 ? 10 : 1;
    while (running && !failed) {
        tick(count);
        if (!smoke && !start) start = read_schedule();
        if (start && turn < turns) {
            uint64_t due = start + turn * interval;
            uint64_t at = now_ns();
            if (at >= due) {
                if (at - due >= interval) { failed = true; break; }
                for (int d = 0; d < devices && !failed; ++d) {
                    for (int first = 0; first < POINTS && !failed; first += SERIES) {
                        for (int c = 0; c < count; ++c)
                            if (!issue(&stations[c], d, first, turn)) { failed = true; break; }
                    }
                    tick(count);
                }
                printf("round %u %" PRIu64 " %" PRIu64 "\n", turn, at, now_ns());
                fflush(stdout);
                ++turn;
            }
        }
        if (turn > 0)
            advance_pending(count, turn * (unsigned)devices * (POINTS / SERIES));
        sleep_start = now_ns();
        Thread_sleep(1);
        sleep_end = now_ns();
    }
    for (int i = 0; i < count; ++i) {
        struct station* s = &stations[i];
        if (s->server) {
            CS104_Slave_stopThreadless(s->server);
            CS104_Slave_destroy(s->server);
        }
        if (!smoke) printf("station %u %u %u %u %u\n", s->index, s->opened, s->started, s->requests, s->sent);
    }
    if (evidence && fclose(evidence) != 0) failed = true;
    if (commands && fclose(commands) != 0) failed = true;
    if (!smoke) {
        FILE* output = fopen("station-ack.bin", "wbx");
        if (!output) failed = true;
        else {
            if (fwrite(supervisory, sizeof(supervisory[0]), receipts, output) != receipts)
                failed = true;
            if (fclose(output) != 0) failed = true;
        }
    }
    return failed || (!smoke && turn != turns) ? 4 : 0;
}
