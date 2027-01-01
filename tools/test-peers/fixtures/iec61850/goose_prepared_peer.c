/* Independent public libIEC61850 publisher for the complete prepared-source fixture. */
#include "goose_publisher.h"
#include "linked_list.h"
#include "mms_value.h"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(int argc, char** argv) {
    if (argc != 2) return 2;
    CommParameters parameters = {.vlanPriority = 4, .vlanId = 0,
        .appId = 0x8001, .dstAddress = {1, 12, 205, 1, 0, 1}};
    GoosePublisher publisher = GoosePublisher_createEx(&parameters, argv[1], true);
    if (!publisher) return 3;
    GoosePublisher_setGoCbRef(publisher, "PlantDomain/LLN0$GO$events");
    GoosePublisher_setDataSetRef(publisher, "PlantDomain/LLN0$Events");
    GoosePublisher_setGoID(publisher, "qualified-events");
    GoosePublisher_setConfRev(publisher, 7);
    GoosePublisher_setTimeAllowedToLive(publisher, 200);
    GoosePublisher_setStNum(publisher, 1);
    GoosePublisher_setSqNum(publisher, 0);
    LinkedList values = LinkedList_create();
    MmsValue* value = MmsValue_newBoolean(true);
    if (!values || !value) {
        if (values) LinkedList_destroyStatic(values);
        if (value) MmsValue_delete(value);
        GoosePublisher_destroy(publisher);
        return 3;
    }
    LinkedList_add(values, value);
    int result = 0;
    for (unsigned int index = 0; index < 80; ++index) {
        if (GoosePublisher_publish(publisher, values) != 0) {result = 4; break;}
        usleep(10000);
    }
    LinkedList_destroyDeep(values, (LinkedListValueDeleteFunction)MmsValue_delete);
    GoosePublisher_destroy(publisher);
    if (!result) puts("published=80 appid=8001 vlan=0 priority=4");
    return result;
}
