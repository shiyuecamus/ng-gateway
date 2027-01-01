/* Independent public libIEC61850 MMS server for the complete GOOSE engineering source. */
#include "iec61850_server.h"
#include "iec61850_dynamic_model.h"
#include "hal_thread.h"
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile sig_atomic_t running = 1;
static void stop_server(int signal_number) {(void)signal_number;running = 0;}

int main(int argc, char** argv) {
    if (argc != 2 && argc != 3) return 2;
    bool narrow_namespace = argc == 3 && !strcmp(argv[2], "narrow-namespace");
    bool absent_ex = argc == 3 && !strcmp(argv[2], "absent-ex-metadata");
    if (argc == 3 && !narrow_namespace && !absent_ex) return 2;
    DataAttributeType namespace_type = narrow_namespace ? IEC61850_VISIBLE_STRING_32 : IEC61850_VISIBLE_STRING_255;
    char* end = NULL;
    long port = strtol(argv[1], &end, 10);
    if (!end || *end || port < 1 || port > 65535) return 2;
    IedModel* model = IedModel_create("I");
    LogicalDevice* device = model ? LogicalDevice_createEx("LD", model, "PlantDomain") : NULL;
    LogicalNode* zero = device ? LogicalNode_create("LLN0", device) : NULL;
    LogicalNode* gio = device ? LogicalNode_create("GGIO1", device) : NULL;
    DataObject* plate_zero = zero ? DataObject_create("NamPlt", (ModelNode*)zero, 0) : NULL;
    DataObject* plate_gio = gio ? DataObject_create("NamPlt", (ModelNode*)gio, 0) : NULL;
    DataObject* ind = gio ? DataObject_create("Ind", (ModelNode*)gio, 0) : NULL;
    DataAttribute* value = ind ? DataAttribute_create("stVal", (ModelNode*)ind, IEC61850_BOOLEAN, IEC61850_FC_ST, 0, 0, 0) : NULL;
    const char* names[] = {"ldNs", "lnNs", "dataNs", "cdcNs"};
    DataAttribute* namespaces[10] = {0};
    if (!model || !plate_zero || !plate_gio || !value) {if (model) IedModel_destroy(model);return 2;}
    int namespace_count = absent_ex ? 1 : 10;
    DataAttribute* vendor = NULL;
    if (absent_ex) {
        namespaces[0] = DataAttribute_create("ldNs", (ModelNode*)plate_zero, namespace_type, IEC61850_FC_EX, 0, 0, 0);
        vendor = DataAttribute_create("vendor", (ModelNode*)plate_gio, IEC61850_VISIBLE_STRING_255, IEC61850_FC_DC, 0, 0, 0);
        if (!vendor) {IedModel_destroy(model);return 2;}
    } else {
        for (int index = 0; index < 4; ++index) {
            namespaces[index] = DataAttribute_create(names[index], (ModelNode*)plate_zero, namespace_type, IEC61850_FC_EX, 0, 0, 0);
            namespaces[index + 4] = DataAttribute_create(names[index], (ModelNode*)plate_gio, namespace_type, IEC61850_FC_EX, 0, 0, 0);
        }
        namespaces[8] = DataAttribute_create("dataNs", (ModelNode*)ind, namespace_type, IEC61850_FC_EX, 0, 0, 0);
        namespaces[9] = DataAttribute_create("cdcNs", (ModelNode*)ind, namespace_type, IEC61850_FC_EX, 0, 0, 0);
    }
    for (int index = 0; index < namespace_count; ++index) if (!namespaces[index]) {IedModel_destroy(model);return 2;}
    DataSet* set = DataSet_create("Events", zero);
    if (!set || !DataSetEntry_create(set, "GGIO1$ST$Ind$stVal", -1, NULL)) {IedModel_destroy(model);return 2;}
    IedServerConfig config = IedServerConfig_create();
    if (!config) {IedModel_destroy(model);return 2;}
    IedServerConfig_setEdition(config, IEC_61850_EDITION_2);
    IedServer server = IedServer_createWithConfig(model, NULL, config);
    IedServerConfig_destroy(config);
    if (!server) {IedModel_destroy(model);return 2;}
    IedServer_setLocalIpAddress(server, "127.0.0.1");
    IedServer_updateBooleanAttributeValue(server, value, true);
    /* Independent synthetic owner fixtures retain distinct CDC and LN namespace facts. */
    char ln_namespace[] = "IEC 61850-7-4:2007A";
    char cdc_namespace[] = "IEC 61850-7-3:2007A";
    for (int index = 0; index < namespace_count; ++index) {
        char* name = !absent_ex && (index == 3 || index == 7 || index == 9)
            ? cdc_namespace : ln_namespace;
        IedServer_updateVisibleStringAttributeValue(server, namespaces[index], name);
    }
    if (vendor) IedServer_updateVisibleStringAttributeValue(server, vendor, "Reference public model");
    IedServer_start(server, (int)port);
    if (!IedServer_isRunning(server)) {IedServer_destroy(server);IedModel_destroy(model);return 3;}
    signal(SIGINT, stop_server);signal(SIGTERM, stop_server);
    puts("READY");fflush(stdout);
    while (running) Thread_sleep(5);
    IedServer_stop(server);IedServer_destroy(server);IedModel_destroy(model);
    return 0;
}
