/* Independent local OPC UA event source. The only writable values are in this
 * disposable process. The gateway receives a read-only monitored namespace. */
#include <open62541/server.h>
#include <open62541/server_config_default.h>
#include <open62541/util.h>
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
enum { WIDTH = 10000, BUCKET = 1000, FIRST = 1001 };
static UA_UInt16 ns;
static unsigned lane, count, edition;
static UA_UInt32 registered[WIDTH], item[WIDTH], handle[WIDTH];
static UA_UInt32 opened, removed, active, created, subscriptions, generations;
static UA_UInt32 reads, browses, writes, calls, publishes, republish;
static int failure;
static bool attached[WIDTH];
/* Bulk subscription retirement suppresses the individual application-event
 * callback. The documented registration hook still follows each attached
 * monitored item to its final removal. */
static void lifetime(UA_Server *server, const UA_NodeId *session, void *sessionContext,
                     const UA_NodeId *node, void *context, UA_UInt32 attribute, UA_Boolean gone) {
    (void)server;
    (void)session;
    (void)sessionContext;
    (void)context;
    if (!node || node->namespaceIndex != ns || node->identifierType != UA_NODEIDTYPE_NUMERIC ||
        node->identifier.numeric < FIRST || node->identifier.numeric >= FIRST + count ||
        attribute != UA_ATTRIBUTEID_VALUE) {
        failure = 19;
        return;
    }
    unsigned i = node->identifier.numeric - FIRST;
    if (gone) {
        if (!attached[i] || !active || !registered[i]) {
            failure = 20;
            return;
        }
        attached[i] = false;
        active--;
        removed++;
    } else {
        if (attached[i] || registered[i]) {
            failure = 21;
            return;
        }
        attached[i] = true;
        active++;
    }
}
static UA_UInt32 service_faults, polling_changes;
static UA_Double revised;
static uint64_t tick(void) {
    struct timespec stamp;
    if (clock_gettime(CLOCK_MONOTONIC, &stamp))
        abort();
    return (uint64_t)stamp.tv_sec * 1000000000ull + (uint64_t)stamp.tv_nsec;
}
static int number(const char *text, unsigned min, unsigned max, unsigned *dst) {
    char *end = NULL;
    errno = 0;
    unsigned long n = strtoul(text, &end, 10);
    if (errno || !end || !text[0] || *end || n < min || n > max)
        return 0;
    *dst = (unsigned)n;
    return 1;
}
static void stats(const char *where) {
    printf("FACT %s %" PRIu64 " %u %u %u %u %u %u %u %u %u %u %u %u %u %u %d\n", where, tick(),
           opened, removed, active, created, subscriptions, generations, reads, browses, writes,
           calls, publishes, republish, service_faults, polling_changes, failure);
    fflush(stdout);
}
#define FIELD(name, type)                                                                          \
    UA_KeyValueMap_getScalar(&payload, UA_QUALIFIEDNAME(0, name), &UA_TYPES[UA_TYPES_##type])
static void observed(UA_Server *server, UA_ApplicationNotificationType type,
                     const UA_KeyValueMap payload) {
    (void)server;
    if (type == UA_APPLICATIONNOTIFICATIONTYPE_SERVICE_BEGIN) {
        const UA_NodeId *id = FIELD("service-type", NODEID);
        if (!id || id->identifierType != UA_NODEIDTYPE_NUMERIC || id->namespaceIndex) {
            service_faults++;
            return;
        }
        switch (id->identifier.numeric) {
        case UA_NS0ID_READREQUEST:
            reads++;
            break;
        case UA_NS0ID_BROWSEREQUEST:
        case UA_NS0ID_BROWSENEXTREQUEST:
            browses++;
            break;
        case UA_NS0ID_WRITEREQUEST:
            writes++;
            break;
        case UA_NS0ID_CALLREQUEST:
            calls++;
            break;
        case UA_NS0ID_PUBLISHREQUEST:
            publishes++;
            break;
        case UA_NS0ID_REPUBLISHREQUEST:
            republish++;
            break;
        default:
            break;
        }
        return;
    }
    if (type == UA_APPLICATIONNOTIFICATIONTYPE_SESSION_ACTIVATED) {
        generations++;
        return;
    }
    if (type == UA_APPLICATIONNOTIFICATIONTYPE_SUBSCRIPTION_CREATED) {
        const UA_UInt32 *sid = FIELD("subscription-id", UINT32);
        const UA_Double *interval = FIELD("publishing-interval", DOUBLE);
        if (!sid || !interval || !*sid || *interval != 100.0) {
            failure = 10;
            return;
        }
        revised = *interval;
        subscriptions++;
        printf("PUBLISHING %u %.17g\n", *sid, *interval);
        fflush(stdout);
        return;
    }
    if (type == UA_APPLICATIONNOTIFICATIONTYPE_MONITOREDITEM_MODIFIED ||
        type == UA_APPLICATIONNOTIFICATIONTYPE_MONITOREDITEM_MONITORINGMODE) {
        polling_changes++;
        return;
    }
    if (type != UA_APPLICATIONNOTIFICATIONTYPE_MONITOREDITEM_CREATED &&
        type != UA_APPLICATIONNOTIFICATIONTYPE_MONITOREDITEM_DELETE)
        return;
    const UA_NodeId *id = FIELD("target-node", NODEID);
    const UA_UInt32 *sid = FIELD("subscription-id", UINT32);
    const UA_UInt32 *mid = FIELD("monitoreditem-id", UINT32);
    const UA_UInt32 *client = FIELD("client-handle", UINT32);
    const UA_UInt32 *attribute = FIELD("attribute-id", UINT32);
    const UA_UInt32 *queue = FIELD("queue-size", UINT32);
    const UA_Boolean *discard = FIELD("discard-oldest", BOOLEAN);
    const UA_Double *sampling = FIELD("sampling-interval", DOUBLE);
    if (!id || id->namespaceIndex != ns || id->identifierType != UA_NODEIDTYPE_NUMERIC ||
        id->identifier.numeric < FIRST || id->identifier.numeric >= FIRST + count || !sid ||
        !*sid || !mid || !*mid || !client || !attribute || *attribute != UA_ATTRIBUTEID_VALUE ||
        !queue || !discard || !sampling) {
        failure = 11;
        return;
    }
    unsigned at = id->identifier.numeric - FIRST;
    if (type == UA_APPLICATIONNOTIFICATIONTYPE_MONITOREDITEM_DELETE) {
        if (attached[at] || registered[at] != *sid || item[at] != *mid || handle[at] != *client) {
            failure = 12;
            return;
        }
        return;
    }
    if (!attached[at] || registered[at] || *queue != 4 || !*discard || *sampling != 100.0 ||
        revised != 100.0) {
        failure = 13;
        return;
    }
    registered[at] = *sid;
    item[at] = *mid;
    handle[at] = *client;
    opened++;
    printf("ITEM %u %u %u %u %.17g %u %u\n", at, *sid, *mid, *client, *sampling, *queue, *discard);
    if (opened == count && active == count) {
        created++;
        stats("registered");
    }
}

static UA_Int32 baseline(UA_UInt32 at) {
    return (UA_Int32)(edition * 10000000 + lane * 1000000 + at * 10);
}
static int build(UA_Server *server, UA_UInt32 at) {
    char name[64];
    int n = snprintf(name, sizeof(name), "p_%u_%u", lane, at);
    if (n < 1 || (size_t)n >= sizeof(name))
        return 1;
    UA_VariableAttributes attrs = UA_VariableAttributes_default;
    UA_Int32 initial = baseline(at) + 1;
    attrs.dataType = UA_TYPES[UA_TYPES_INT32].typeId;
    attrs.displayName = UA_LOCALIZEDTEXT("en-US", name);
    attrs.accessLevel = UA_ACCESSLEVELMASK_READ;
    attrs.userAccessLevel = UA_ACCESSLEVELMASK_READ;
    attrs.valueRank = UA_VALUERANK_SCALAR;
    attrs.minimumSamplingInterval = 100.0;
    UA_Variant_setScalar(&attrs.value, &initial, &UA_TYPES[UA_TYPES_INT32]);
    return UA_Server_addVariableNode(server, UA_NODEID_NUMERIC(ns, FIRST + at),
                                     UA_NODEID_NUMERIC(0, UA_NS0ID_OBJECTSFOLDER),
                                     UA_NODEID_NUMERIC(0, UA_NS0ID_ORGANIZES),
                                     UA_QUALIFIEDNAME(ns, name),
                                     UA_NODEID_NUMERIC(0, UA_NS0ID_BASEDATAVARIABLETYPE), attrs,
                                     NULL, NULL) != UA_STATUSCODE_GOOD;
}
static int write_range(UA_Server *server, char event) {
    uint64_t at_ns = tick();
    UA_UInt32 numberToWrite = count;
    int code = 4;
    switch (event) {
    case 's':
        numberToWrite = lane == 0 ? 1 : 0;
        code = 2;
        break;
    case 'b':
        numberToWrite = lane == 0 ? 100 : 0;
        code = 3;
        break;
    case 'q':
    case 'r':
        numberToWrite = lane == 0 ? 1 : 0;
        break;
    case 'a':
        break;
    case 'o':
        numberToWrite = lane == 0 ? 1 : 0;
        code = 5;
        break;
    default:
        return 1;
    }
    if (active != count || created != 1 || opened != count || removed || !subscriptions ||
        generations != 1)
        return 2;
    for (UA_UInt32 at = 0; at < numberToWrite; at++) {
        UA_Int32 next = baseline(at) + code;
        UA_DataValue value;
        UA_DataValue_init(&value);
        UA_Variant_setScalar(&value.value, &next, &UA_TYPES[UA_TYPES_INT32]);
        value.hasValue = true;
        value.hasStatus = true;
        value.status = (event == 'q') ? UA_STATUSCODE_UNCERTAINSUBNORMAL : UA_STATUSCODE_GOOD;
        value.hasSourceTimestamp = true;
        value.sourceTimestamp = UA_DateTime_now() - (event == 'o' ? (UA_DateTime)10000000 * 60 : 0);
        UA_StatusCode res =
            UA_Server_writeDataValue(server, UA_NODEID_NUMERIC(ns, FIRST + at), value);
        if (res != UA_STATUSCODE_GOOD) {
            fprintf(stderr, "invalid setter 0x%x\n", res);
            return 3;
        }
    }
    printf("ISSUED %c %" PRIu64 " %" PRIu64 " %u\n", event, at_ns, tick(), numberToWrite);
    char name[2] = {event, 0};
    stats(name);
    return 0;
}
int main(int argc, char **argv) {
    unsigned port;
    if (argc != 5 || !number(argv[1], 1025, 65535, &port) ||
        !number(argv[2], 1000, WIDTH, &count) || (count != 1000 && count != WIDTH) ||
        !number(argv[3], 0, 9, &lane) || !number(argv[4], 0, 1, &edition))
        return 2;
    UA_ServerConfig config;
    memset(&config, 0, sizeof(config));
    if (UA_ServerConfig_setMinimal(&config, (UA_UInt16)port, NULL) != UA_STATUSCODE_GOOD)
        return 3;
    char local[64];
    int n = snprintf(local, sizeof(local), "opc.tcp://127.0.0.1:%u/", port);
    if (n < 1 || (size_t)n >= sizeof(local) || config.serverUrlsSize != 1)
        return 4;
    UA_String_clear(&config.serverUrls[0]);
    config.serverUrls[0] = UA_STRING_ALLOC(local);
    if (config.serverUrls[0].length != (size_t)n)
        return 5;
    config.maxSessions = 4;
    config.maxSecureChannels = 8;
    config.maxSubscriptions = 32;
    config.maxMonitoredItems = WIDTH;
    config.maxMonitoredItemsPerSubscription = WIDTH;
    config.maxMonitoredItemsPerCall = 250;
    config.publishingIntervalLimits.min = 100.0;
    config.samplingIntervalLimits.min = 100.0;
    config.globalNotificationCallback = observed;
    config.monitoredItemRegisterCallback = lifetime;
    UA_Server *server = UA_Server_newWithConfig(&config);
    if (!server)
        return 6;
    if (edition)
        UA_Server_addNamespace(server, "urn:ng:other:outage");
    ns = UA_Server_addNamespace(server, "urn:ng:changes");
    if (ns == 0)
        return 7;
    for (unsigned at = 0; at < count; at++) {
        if (build(server, at)) {
            fprintf(stderr, "node creation failed at %u\n", at);
            return 8;
        }
    }
    if (UA_Server_run_startup(server) != UA_STATUSCODE_GOOD)
        return 9;
    printf("READY %u %u %u %u %u\n", port, lane, ns, count, edition);
    fflush(stdout);
    while (!failure) {
        UA_Server_run_iterate(server, false);
        struct pollfd fds = {.fd = 0, .events = POLLIN};
        int available = poll(&fds, 1, 1);
        if (available < 0 && errno == EINTR)
            continue;
        if (available < 0) {
            failure = 14;
            break;
        }
        if (available > 0) {
            char action = 0;
            if (read(0, &action, 1) != 1) {
                failure = 15;
                break;
            }
            if (action == 'x')
                break;
            if (action == '?')
                stats("state");
            else if (write_range(server, action)) {
                failure = 16;
                break;
            }
        }
    }
    stats("stopping");
    if (UA_Server_run_shutdown(server) != UA_STATUSCODE_GOOD)
        return 17;
    if (UA_Server_delete(server) != UA_STATUSCODE_GOOD)
        return 18;
    stats("stopped");
    return failure;
}
