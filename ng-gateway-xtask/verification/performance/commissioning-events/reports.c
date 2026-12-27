/* Independent, loopback-only IEC 61850 URCB event station.
 * Embedded application events arrive solely from the disposable parent via stdin.
 * A structured MX member carries v, q and t. Only v is mapped to the public point. */
#include "iec61850_server.h"
#include "iec61850_dynamic_model.h"
#include "iec61850_cdc.h"
#include "hal_time.h"
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

enum { MAX_SIGNALS = 4000, PER_SET = 250, PER_OBJECT = 4, MAX_BLOCKS = MAX_SIGNALS / PER_SET };
static unsigned client_reads;
static unsigned changes, connections, disconnects, active, errors, refreshed, requests;
static unsigned enabled, disabled, created, gi, overflows, lane, edition, population;
static unsigned membership[MAX_BLOCKS], interrogations[MAX_BLOCKS], emitted[MAX_BLOCKS];
static ReportControlBlock *controls[MAX_BLOCKS];
static DataAttribute *values[MAX_SIGNALS];
static DataAttribute *times[MAX_SIGNALS];
static DataAttribute *qualities[MAX_SIGNALS];
static uint64_t tick(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        abort();
    return (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
}
static unsigned number(const char *s, unsigned lo, unsigned hi) {
    char *tail = 0;
    unsigned long n = strtoul(s, &tail, 10);
    if (!s[0] || !tail || *tail || n < lo || n > hi)
        exit(2);
    return (unsigned)n;
}
static void summary(const char *tag) {
    printf("COUNT %s %" PRIu64 " %u %u %u %u %u %u %u %u %u %u %u %u\n", tag, tick(), connections,
           disconnects, active, enabled, disabled, created, gi, overflows, requests, refreshed,
           changes, errors);
    printf("READS %s %u\n", tag, client_reads);
    fflush(stdout);
}
static MmsDataAccessError incoming_read(LogicalDevice *ld, LogicalNode *ln, DataObject *object,
                                        FunctionalConstraint fc, ClientConnection c,
                                        void *context) {
    (void)ld;
    (void)ln;
    (void)object;
    (void)c;
    (void)context;
    if (fc == IEC61850_FC_MX)
        client_reads++;
    return DATA_ACCESS_ERROR_SUCCESS;
}
static void associated(IedServer self, ClientConnection c, bool connected, void *ctx) {
    (void)self;
    (void)ctx;
    (void)c;
    if (connected) {
        connections++;
        active++;
    } else {
        disconnects++;
        if (active)
            active--;
        else
            errors++;
    }
    summary(connected ? "online" : "offline");
}
static void callback(void *ctx, ReportControlBlock *control, ClientConnection c,
                     IedServer_RCBEventType kind, const char *name, MmsDataAccessError status) {
    (void)ctx;
    (void)c;
    unsigned index = 0;
    for (; index < population / PER_SET && controls[index] != control; index++) {
    }
    if (index == population / PER_SET) {
        errors++;
        return;
    }
    if (status != DATA_ACCESS_ERROR_SUCCESS)
        errors++;
    switch (kind) {
    case RCB_EVENT_ENABLE:
        enabled++;
        membership[index]++;
        break;
    case RCB_EVENT_DISABLE:
        disabled++;
        break;
    case RCB_EVENT_GI:
        gi++;
        interrogations[index]++;
        if (gi == population / PER_SET)
            summary("primed");
        break;
    case RCB_EVENT_GET_PARAMETER:
        refreshed++;
        return;
    case RCB_EVENT_SET_PARAMETER:
        requests++;
        break;
    case RCB_EVENT_REPORT_CREATED:
        created++;
        emitted[index]++;
        break;
    case RCB_EVENT_OVERFLOW:
        overflows++;
        break;
    default:
        break;
    }
    printf("RCB %u %d %d %s %" PRIu64 "\n", index, (int)kind, (int)status, name ? name : "-",
           tick());
    fflush(stdout);
}
static int32_t seed(unsigned id) {
    return (int32_t)(edition * 100000000 + lane * 1000000 + id * 10);
}

static int changeset(IedServer server, char mode) {
    unsigned n = population;
    int code = 4;
    switch (mode) {
    case 'i':
        code = 1;
        break;
    case 's':
        n = lane ? 0 : 1;
        code = 2;
        break;
    case 'b':
        n = lane ? 0 : 100;
        code = 3;
        break;
    case 'a':
        break;
    case 'q':
    case 'r':
        n = lane ? 0 : 1;
        break;
    case 'o':
        n = lane ? 0 : 1;
        code = 5;
        break;
    default:
        return 1;
    }
    if (mode != 'i' && (active != 1 || connections != 1 || enabled != population / PER_SET ||
                        disabled || gi != enabled))
        return 2;
    uint64_t start = tick();
    uint64_t stamp = Hal_getTimeInMs() - ((mode == 'o') ? 60000 : 0);
    IedServer_lockDataModel(server);
    for (unsigned j = 0; j < n; j++) {
        if (mode != 'q' && mode != 'r') {
            IedServer_updateUTCTimeAttributeValue(server, times[j], stamp);
            IedServer_updateInt32AttributeValue(server, values[j], seed(j) + code);
        }
        if (mode == 'i' || mode == 'q' || mode == 'r')
            IedServer_updateQuality(server, qualities[j],
                                    mode == 'q' ? QUALITY_VALIDITY_QUESTIONABLE
                                                : QUALITY_VALIDITY_GOOD);
    }
    IedServer_unlockDataModel(server);
    changes += n;
    printf("ISSUED %c %" PRIu64 " %" PRIu64 " %u %" PRIu64 "\n", mode, start, tick(), n, stamp);
    fflush(stdout);
    return 0;
}
static int build(IedModel *model) {
    LogicalDevice *ld = LogicalDevice_create("LD0", model);
    LogicalNode *lln = LogicalNode_create("LLN0", ld);
    if (!lln || !CDC_ENS_create("Mod", (ModelNode *)lln, 0))
        return 3;
    LogicalNode *io = LogicalNode_create("GGIO1", ld);
    if (!io)
        return 4;
    DataObject *box = NULL;
    for (unsigned k = 0; k < population; k++) {
        if (k % PER_OBJECT == 0) {
            char label[28];
            snprintf(label, sizeof(label), "Block%u", k / PER_OBJECT + 1);
            box = DataObject_create(label, (ModelNode *)io, 0);
            if (!box)
                return 5;
        }
        char label[28];
        snprintf(label, sizeof(label), "s%u", k % PER_OBJECT + 1);
        DataAttribute *s = DataAttribute_create(label, (ModelNode *)box, IEC61850_CONSTRUCTED,
                                                IEC61850_FC_MX, 0, 0, 0);
        if (!s)
            return 6;
        values[k] = DataAttribute_create("v", (ModelNode *)s, IEC61850_INT32, IEC61850_FC_MX,
                                         TRG_OPT_DATA_CHANGED, 0, 0);
        qualities[k] = DataAttribute_create("q", (ModelNode *)s, IEC61850_QUALITY, IEC61850_FC_MX,
                                            TRG_OPT_QUALITY_CHANGED, 0, 0);
        times[k] =
            DataAttribute_create("t", (ModelNode *)s, IEC61850_TIMESTAMP, IEC61850_FC_MX, 0, 0, 0);
        if (!values[k] || !times[k] || !qualities[k])
            return 7;
    }
    for (unsigned block = 0; block < population / PER_SET; block++) {
        char set_name[20], rcb[20], id[20];
        snprintf(set_name, sizeof(set_name), "Signals%u", block + 1);
        snprintf(rcb, sizeof(rcb), "Events%u", block + 1);
        snprintf(id, sizeof(id), "Report%u", block + 1);
        DataSet *set = DataSet_create(set_name, lln);
        if (!set)
            return 8;
        for (unsigned i = 0; i < PER_SET; i++) {
            unsigned off = block * PER_SET + i;
            char address[80];
            snprintf(address, sizeof(address), "GGIO1$MX$Block%u$s%u", off / PER_OBJECT + 1,
                     off % PER_OBJECT + 1);
            if (!DataSetEntry_create(set, address, -1, NULL))
                return 9;
        }
        const uint8_t fields = RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP | RPT_OPT_REASON_FOR_INCLUSION |
                               RPT_OPT_DATA_SET | RPT_OPT_DATA_REFERENCE | RPT_OPT_CONF_REV;
        controls[block] = ReportControlBlock_create(
            rcb, lln, id, false, set_name, 1,
            TRG_OPT_DATA_CHANGED | TRG_OPT_QUALITY_CHANGED | TRG_OPT_GI, fields, 0, 0);
        if (!controls[block])
            return 10;
    }
    return 0;
}
int main(int argc, char **argv) {
    if (argc != 5)
        return 2;
    unsigned port = number(argv[1], 1025, 65535);
    population = number(argv[2], 1000, MAX_SIGNALS);
    if (population % PER_SET)
        return 2;
    lane = number(argv[3], 0, 24);
    edition = number(argv[4], 0, 1);
    char model_name[32];
    snprintf(model_name, sizeof(model_name), "Bench%u", lane);
    IedModel *model = IedModel_create(model_name);
    if (!model)
        return 3;
    int rc = build(model);
    if (rc)
        return rc;
    IedServerConfig options = IedServerConfig_create();
    if (!options)
        return 11;
    IedServerConfig_setEdition(options, IEC_61850_EDITION_2);
    IedServer server = IedServer_createWithConfig(model, NULL, options);
    IedServerConfig_destroy(options);
    if (!server)
        return 12;
    IedServer_setLocalIpAddress(server, "127.0.0.1");
    IedServer_setConnectionIndicationHandler(server, associated, NULL);
    IedServer_setRCBEventHandler(server, callback, NULL);
    IedServer_setReadAccessHandler(server, incoming_read, NULL);
    if (changeset(server, 'i') != 0)
        return 13;
    IedServer_startThreadless(server, (int)port);
    if (!IedServer_isRunning(server))
        return 14;
    printf("READY %u %u %u %u %u\n", port, lane, edition, population, population / PER_SET);
    fflush(stdout);
    while (rc == 0) {
        /* Let the stack wake the station immediately for a real MMS request.
         * A blocking 1ms stdin sleep after every handled frame injects a delay
         * into every service exchange. The periodic check still runs at idle. */
        IedServer_waitReady(server, 1);
        IedServer_processIncomingData(server);
        IedServer_performPeriodicTasks(server);
        struct pollfd input = {.fd = 0, .events = POLLIN};
        int pending = poll(&input, 1, 0);
        if (pending < 0 && errno == EINTR)
            continue;
        if (pending < 0) {
            rc = 20;
            break;
        }
        if (pending) {
            char mode = 0;
            if (read(0, &mode, 1) != 1) {
                rc = 21;
                break;
            }
            if (mode == 'x')
                break;
            if (mode == '?')
                summary("state");
            else {
                int result = changeset(server, mode);
                if (result)
                    rc = 21 + result;
            }
        }
    }
    IedServer_stopThreadless(server);
    IedServer_destroy(server);
    IedModel_destroy(model);
    for (unsigned i = 0; i < population / PER_SET; i++)
        printf("MEMBER %u %u %u %u\n", i, membership[i], interrogations[i], emitted[i]);
    summary("stopped");
    return rc;
}
