/* Test-only public libIEC61850 publisher calls; the HAL only records its output. */
#include "goose_publisher.h"
#include "hal_ethernet.h"
#include "iec61850_common.h"
#include "linked_list.h"
#include "mms_value.h"
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

struct sEthernetSocket { bool active; };
static struct sEthernetSocket capture_socket;
static uint8_t last_frame[16384];
static int last_length;

void Ethernet_getInterfaceMACAddress(const char* interface_id, uint8_t* address) {
    const uint8_t source[6] = {2, 17, 34, 51, 68, 85};
    if (interface_id && !strcmp(interface_id, "fixture-only"))
        memcpy(address, source, sizeof(source));
    else
        memset(address, 0, sizeof(source));
}

EthernetSocket Ethernet_createSocket(const char* interface_id, uint8_t* destination) {
    if (!interface_id || strcmp(interface_id, "fixture-only") || !destination)
        return NULL;
    capture_socket.active = true;
    return &capture_socket;
}

void Ethernet_destroySocket(EthernetSocket socket) {
    if (socket == &capture_socket) socket->active = false;
}

void Ethernet_sendPacket(EthernetSocket socket, uint8_t* bytes, int length) {
    last_length = 0;
    if (socket != &capture_socket || !socket->active || length < 22 ||
        (size_t)length > sizeof(last_frame)) return;
    memcpy(last_frame, bytes, (size_t)length);
    last_length = length;
}

static int emit(GoosePublisher publisher, LinkedList values, const char* label) {
    if (GoosePublisher_publish(publisher, values) != 0 || last_length == 0)
        return 2;
    printf("%s=", label);
    for (int index = 0; index < last_length; index++) printf("%02x", last_frame[index]);
    putchar('\n');
    return 0;
}

static int produce(bool vlan, uint16_t identifier, bool simulation, bool commissioning,
    uint32_t state_number, uint32_t sequence_number, const char* label, bool rollovers, uint16_t app_id) {
    CommParameters parameters = {.vlanPriority = 5, .vlanId = identifier,
        .appId = app_id, .dstAddress = {1, 12, 205, 1, 0, 1}};
    GoosePublisher publisher = GoosePublisher_createEx(&parameters, "fixture-only", vlan);
    if (!publisher) return 2;
    GoosePublisher_setGoCbRef(publisher, "FixtureLD/LLN0$GO$events");
    GoosePublisher_setDataSetRef(publisher, "FixtureLD/LLN0$values");
    GoosePublisher_setGoID(publisher, "fixture-events");
    GoosePublisher_setConfRev(publisher, 42);
    GoosePublisher_setTimeAllowedToLive(publisher, 1000);
    GoosePublisher_setSimulation(publisher, simulation);
    GoosePublisher_setNeedsCommission(publisher, commissioning);
    GoosePublisher_setStNum(publisher, state_number);
    GoosePublisher_setSqNum(publisher, sequence_number);
    LinkedList values = LinkedList_create();
    MmsValue* value = MmsValue_newBoolean(true);
    Quality quality = QUALITY_VALIDITY_GOOD;
    Quality_setFlag(&quality, QUALITY_TEST);
    MmsValue* raw_quality = Quality_toMmsValue(&quality, NULL);
    MmsValue* timestamp = MmsValue_newUtcTimeByMsTime(0);
    MmsValue* duplicate = MmsValue_newBoolean(true);
    if (!values || !value || !raw_quality || !timestamp || !duplicate) {
        if (values) LinkedList_destroyStatic(values);
        if (value) MmsValue_delete(value);
        if (raw_quality) MmsValue_delete(raw_quality);
        if (timestamp) MmsValue_delete(timestamp);
        if (duplicate) MmsValue_delete(duplicate);
        GoosePublisher_destroy(publisher);
        return 2;
    }
    uint8_t source_time[8] = {0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f};
    MmsValue_setUtcTimeByBuffer(timestamp, source_time);
    LinkedList_add(values, value);
    LinkedList_add(values, raw_quality);
    LinkedList_add(values, timestamp);
    LinkedList_add(values, duplicate);
    int result = emit(publisher, values, label);
    if (!result && rollovers) result = emit(publisher, values, "sq_rollover");
    if (!result && rollovers) {
        GoosePublisher_increaseStNum(publisher);
        result = emit(publisher, values, "st_rollover");
    }
    LinkedList_destroyDeep(values, (LinkedListValueDeleteFunction)MmsValue_delete);
    GoosePublisher_destroy(publisher);
    return result;
}

int main(void) {
    if (produce(false, 0, false, false, 1, 0, "untagged", false, 0x1000)) return 2;
    if (produce(true, 0, false, false, 1, 0, "vlan_zero", false, 0x1000)) return 2;
    if (produce(true, 4094, false, false, 7, 1, "vlan_high", false, 0x1000)) return 2;
    if (produce(true, 1, true, false, 1, 0, "simulation", false, 0x1000)) return 2;
    if (produce(true, 1, false, true, 1, 0, "commissioning", false, 0x1000)) return 2;
    if (produce(true, 0, false, false, 1, 0, "type1a", false, 0x8001)) return 2;
    return produce(true, 37, false, false, UINT32_MAX, UINT32_MAX, "max_counters", true, 0x1000);
}
