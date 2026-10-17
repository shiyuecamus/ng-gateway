/* Test-only independent libIEC61850 publisher using its real Linux Ethernet HAL. */
#include "goose_publisher.h"
#include "iec61850_common.h"
#include "linked_list.h"
#include "mms_value.h"
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char** argv) {
    if (argc != 7) return 2;
    char* end = NULL;
    errno = 0;
    unsigned long count = strtoul(argv[3], &end, 10);
    if (errno || !end || *end || count == 0 || count > 1000000) return 2;
    errno = 0;
    unsigned long tal = strtoul(argv[5], &end, 10);
    if (errno || !end || *end || tal == 0 || tal > 3600000) return 2;
    errno = 0;
    unsigned long delay = strtoul(argv[6], &end, 10);
    if (errno || !end || *end || delay > 1000000 || strlen(argv[4]) == 0 || strlen(argv[4]) > 512) return 2;
    bool tagged = strcmp(argv[2], "untagged") != 0;
    int identifier = 0;
    if (strcmp(argv[2], "vlan_high") == 0) identifier = 4094;
    else if (strcmp(argv[2], "vlan_zero") != 0 && tagged) return 2;
    CommParameters parameters = {.vlanPriority = 5, .vlanId = identifier,
        .appId = 0x1000, .dstAddress = {1, 12, 205, 1, 0, 1}};
    GoosePublisher publisher = GoosePublisher_createEx(&parameters, argv[1], tagged);
    if (!publisher) return 3;
    GoosePublisher_setGoCbRef(publisher, argv[4]);
    GoosePublisher_setDataSetRef(publisher, "FixtureLD/LLN0$values");
    GoosePublisher_setGoID(publisher, "fixture-events");
    GoosePublisher_setConfRev(publisher, 42);
    GoosePublisher_setTimeAllowedToLive(publisher, (uint32_t)tal);
    GoosePublisher_setStNum(publisher, 1);
    GoosePublisher_setSqNum(publisher, 0);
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
        return 3;
    }
    uint8_t source_time[8] = {0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f};
    MmsValue_setUtcTimeByBuffer(timestamp, source_time);
    LinkedList_add(values, value);
    LinkedList_add(values, raw_quality);
    LinkedList_add(values, timestamp);
    LinkedList_add(values, duplicate);
    int result = 0;
    for (unsigned long index = 0; index < count; ++index) {
        if (GoosePublisher_publish(publisher, values) != 0) {result = 4; break;}
        if (delay) usleep((useconds_t)delay);
    }
    LinkedList_destroyDeep(values, (LinkedListValueDeleteFunction)MmsValue_delete);
    GoosePublisher_destroy(publisher);
    if (!result) printf("published=%lu vlan=%s\n", count, argv[2]);
    return result;
}
