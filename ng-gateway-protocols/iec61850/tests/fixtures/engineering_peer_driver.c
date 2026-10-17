/* Test-only application of pinned libIEC61850 public dynamic-model APIs. */
#include "iec61850_server.h"
#include "iec61850_client.h"
#include "mms_client_connection.h"
#include "iec61850_dynamic_model.h"
#include "hal_thread.h"
#include "hal_time.h"
#ifdef NG_REFERENCE_NATIVE_TLS
#include "tls_config.h"
#endif
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile sig_atomic_t running = 1;
static volatile sig_atomic_t change_requested = 0;

static void signal_received(int number) {
    if (number == SIGUSR1) change_requested = 1;
    else running = 0;
}

#ifdef NG_REFERENCE_NATIVE_TLS
/* Public reference TLS callback supplies exact peer DER and negotiated version. */
static void tls_event(void* parameter, TLSEventLevel level, int code,
    const char* message, TLSConnection connection) {
    (void)parameter; (void)level; (void)message;
    if (code == TLS_EVENT_CODE_INF_SESSION_ESTABLISHED && connection) {
        int length = 0;
        const uint8_t* certificate = TLSConnection_getPeerCertificate(connection, &length);
        if (!certificate || length <= 0 || length > 65536) {
            puts("TLS_EVENT_ERROR=certificate"); fflush(stdout); return;
        }
        printf("TLS_AUTH=%s:", TLSConfigVersion_toString(TLSConnection_getTLSVersion(connection)));
        for (int index = 0; index < length; index++) printf("%02x", certificate[index]);
        putchar('\n'); fflush(stdout);
    } else {
        printf("TLS_EVENT=%i\n", code); fflush(stdout);
    }
}
#endif

static void raw_received(void* parameter, uint8_t* message, int size, bool received) {
    if (parameter != NULL || !received) return;
    printf("received=");
    for (int index = 0; index < size; index++) printf("%02x", message[index]);
    putchar('\n'); fflush(stdout);
}

static int capture(int port) {
    IedConnection connection = IedConnection_create();
    if (!connection) return 2;
    MmsConnection_setRawMessageHandler(IedConnection_getMmsConnection(connection), raw_received, NULL);
    IedClientError error = IED_ERROR_OK;
    IedConnection_connect(connection, &error, "127.0.0.1", port);
    int result = 0;
    if (error == IED_ERROR_OK) {
        bool deletable = false;
        LinkedList directory = IedConnection_getDataSetDirectory(connection, &error, "PlantDomain/LLN0.Events", &deletable);
        if (error != IED_ERROR_OK || !directory || LinkedList_size(directory) != 6) result = 3;
        if (directory) LinkedList_destroyDeep(directory, free);
        if (!result) {
            ClientDataSet values = IedConnection_readDataSetValues(connection, &error, "PlantDomain/LLN0.Events", NULL);
            if (error != IED_ERROR_OK || !values) result = 4;
            if (values) ClientDataSet_destroy(values);
        }
        const char* references[] = {
            "PlantDomain/LLN0.NamPlt.ldNs", "PlantDomain/GGIO1.NamPlt.lnNs",
            "PlantDomain/GGIO1.Ind.dataNs", "PlantDomain/GGIO1.Ind.cdcNs",
            "PlantDomain/GGIO1.Ind.sub(0).dataNs", "PlantDomain/GGIO1.Ind.sub(1).dataNs"
        };
        const char* expected[] = {"ActualLD:2007B", "ActualLN:2007B", "ActualData:2007B",
            "ActualCDC:2007B", "ActualElementZero:2020A", "ActualElementOne:2020A"};
        for (int index = 0; !result && index < 6; index++) {
            MmsValue* value = IedConnection_readObject(connection, &error, references[index], IEC61850_FC_EX);
            if (error != IED_ERROR_OK || !value || MmsValue_getType(value) != MMS_VISIBLE_STRING ||
                strcmp(MmsValue_toString(value), expected[index])) result = 6;
            if (value) MmsValue_delete(value);
        }
    } else result = 5;
    IedConnection_close(connection); IedConnection_destroy(connection);
    return result;
}

int main(int argc, char** argv) {
#ifdef NG_REFERENCE_NATIVE_TLS
    if (argc != 8) return 2;
    bool no_references = !strcmp(argv[3], "no-data-reference");
    bool hierarchy = false;
    bool control_profile = false;
    if (!no_references) return 2;
#else
    if (argc != 3 && argc != 4) return 2;
    bool no_references = argc == 4 && !strcmp(argv[3], "no-data-reference");
    bool hierarchy = argc == 4 && !strcmp(argv[3], "hierarchy");
    bool control_profile = argc == 4 && !strcmp(argv[3], "control-profile");
    if (argc == 4 && !no_references && !hierarchy && !control_profile) return 2;
#endif
    char* end;
    long port = strtol(argv[2], &end, 10);
    if (*end || port < 1 || port > 65535) return 2;
    if (!strcmp(argv[1], "capture")) return capture((int)port);
    IedModel* model = IedModel_create("IED1");
    if (!model) return 2;
    LogicalDevice* device = LogicalDevice_createEx("LD0", model, "PlantDomain");
    LogicalNode* zero = device ? LogicalNode_create("LLN0", device) : NULL;
    LogicalNode* gio = device ? LogicalNode_create("GGIO1", device) : NULL;
    DataObject* ind = gio ? DataObject_create("Ind", (ModelNode*)gio, 0) : NULL;
    DataObject* vector = gio ? DataObject_create("Vector", (ModelNode*)gio, 0) : NULL;
    DataObject* zero_plate = zero ? DataObject_create("NamPlt", (ModelNode*)zero, 0) : NULL;
    DataObject* gio_plate = gio ? DataObject_create("NamPlt", (ModelNode*)gio, 0) : NULL;
    DataAttribute* ld_ns = zero_plate ? DataAttribute_create("ldNs", (ModelNode*)zero_plate,
        IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0) : NULL;
    DataAttribute* ln_ns = gio_plate ? DataAttribute_create("lnNs", (ModelNode*)gio_plate,
        IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0) : NULL;
    DataAttribute* data_ns = ind ? DataAttribute_create("dataNs", (ModelNode*)ind,
        IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0) : NULL;
    DataAttribute* cdc_ns = ind ? DataAttribute_create("cdcNs", (ModelNode*)ind,
        IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0) : NULL;
    DataAttribute* parent_ref = NULL;
    DataAttribute* parent_ns = NULL;
    DataAttribute* control_model = NULL;
    DataAttribute* control_timeout = NULL;
    if (control_profile) {
        control_timeout = ind ? DataAttribute_create("sboTimeout", (ModelNode*)ind,
            IEC61850_INT32U, IEC61850_FC_CF, 0, 0, 0) : NULL;
        control_model = ind ? DataAttribute_create("ctlModel", (ModelNode*)ind,
            IEC61850_ENUMERATED, IEC61850_FC_CF, 0, 0, 0) : NULL;
        if (!control_model || !control_timeout) { IedModel_destroy(model); return 2; }
    }
    if (hierarchy) {
        LogicalDevice* parent = LogicalDevice_createEx("Parent", model, "ParentDomain");
        LogicalNode* parent_zero = parent ? LogicalNode_create("LLN0", parent) : NULL;
        DataObject* parent_plate = parent_zero ? DataObject_create("NamPlt", (ModelNode*)parent_zero, 0) : NULL;
        DataObject* group = zero ? DataObject_create("GrRef", (ModelNode*)zero, 0) : NULL;
        parent_ref = group ? DataAttribute_create("setSrcRef", (ModelNode*)group,
            IEC61850_VISIBLE_STRING_129, IEC61850_FC_SP, 0, 0, 0) : NULL;
        parent_ns = parent_plate ? DataAttribute_create("ldNs", (ModelNode*)parent_plate,
            IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0) : NULL;
        if (!parent_ref || !parent_ns) { IedModel_destroy(model); return 2; }
    }
    DataObject* sub = ind ? DataObject_create("sub", (ModelNode*)ind, 2) : NULL;
    DataAttribute* sub_ns[2] = {NULL, NULL};
    for (int index = 0; sub && index < 2; index++) {
        ModelNode* element = ModelNode_getChildWithIdx((ModelNode*)sub, index);
        if (element) sub_ns[index] = DataAttribute_create("dataNs", element,
            IEC61850_VISIBLE_STRING_255, IEC61850_FC_EX, 0, 0, 0);
    }
    DataAttribute* status = ind ? DataAttribute_create("stVal", (ModelNode*)ind,
        IEC61850_BOOLEAN, IEC61850_FC_ST, TRG_OPT_DATA_CHANGED, 0, 0) : NULL;
    DataAttribute* quality = ind ? DataAttribute_create("q", (ModelNode*)ind,
        IEC61850_QUALITY, IEC61850_FC_ST, TRG_OPT_QUALITY_CHANGED, 0, 0) : NULL;
    DataAttribute* time = ind ? DataAttribute_create("t", (ModelNode*)ind,
        IEC61850_TIMESTAMP, IEC61850_FC_ST, 0, 0, 0) : NULL;
    DataAttribute* magnitude = vector ? DataAttribute_create("mag", (ModelNode*)vector,
        IEC61850_CONSTRUCTED, IEC61850_FC_MX, TRG_OPT_DATA_CHANGED, 3, 0) : NULL;
    DataAttribute* values[3] = {NULL, NULL, NULL};
    for (int index = 0; magnitude && index < 3; index++) {
        ModelNode* element = ModelNode_getChildWithIdx((ModelNode*)magnitude, index);
        if (element) values[index] = DataAttribute_create("f", element,
            IEC61850_FLOAT32, IEC61850_FC_MX, TRG_OPT_DATA_CHANGED, 0, 0);
    }
    DataSet* set = zero ? DataSet_create("Events", zero) : NULL;
    if (!status || !quality || !time || !values[0] || !values[1] || !values[2] || !set ||
        !ld_ns || !ln_ns || !data_ns || !cdc_ns || !sub_ns[0] || !sub_ns[1]) {
        IedModel_destroy(model); return 2;
    }
    if (!DataSetEntry_create(set, "GGIO1$ST$Ind$q", -1, NULL) ||
        !DataSetEntry_create(set, "GGIO1$ST$Ind$stVal", -1, NULL) ||
        !DataSetEntry_create(set, "GGIO1$ST$Ind$stVal", -1, NULL) ||
        !DataSetEntry_create(set, "GGIO1$MX$Vector$mag", 0, "f") ||
        !DataSetEntry_create(set, "GGIO1$MX$Vector$mag", 1, "f") ||
        !DataSetEntry_create(set, "GGIO1$ST$Ind", -1, NULL)) {
        IedModel_destroy(model); return 2;
    }
    uint8_t options = RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP | RPT_OPT_REASON_FOR_INCLUSION |
        RPT_OPT_DATA_SET | RPT_OPT_CONF_REV;
    if (!no_references) options |= RPT_OPT_DATA_REFERENCE;
    if (!ReportControlBlock_create("urEvents01", zero, "ArrayEvents", false, "Events", 7,
        TRG_OPT_DATA_CHANGED | TRG_OPT_QUALITY_CHANGED | TRG_OPT_GI, options, 20, 0)) {
        IedModel_destroy(model); return 2;
    }
    IedServerConfig config = IedServerConfig_create();
    if (!config) { IedModel_destroy(model); return 2; }
    if (!strcmp(argv[1], "ed1")) IedServerConfig_setEdition(config, IEC_61850_EDITION_1);
    else if (!strcmp(argv[1], "ed2")) IedServerConfig_setEdition(config, IEC_61850_EDITION_2);
    else if (!strcmp(argv[1], "ed21")) IedServerConfig_setEdition(config, IEC_61850_EDITION_2_1);
    else { IedServerConfig_destroy(config); IedModel_destroy(model); return 2; }
    TLSConfiguration tls = NULL;
#ifdef NG_REFERENCE_NATIVE_TLS
    tls = TLSConfiguration_create();
    if (!tls) { IedServerConfig_destroy(config); IedModel_destroy(model); return 2; }
    TLSConfiguration_setChainValidation(tls, true);
    TLSConfiguration_setTimeValidation(tls, true);
    TLSConfiguration_setAllowOnlyKnownCertificates(tls, false);
    TLSConfiguration_enableSessionResumption(tls, false);
    TLSConfiguration_setMinTlsVersion(tls, TLS_VERSION_TLS_1_2);
    TLSConfiguration_setMaxTlsVersion(tls, TLS_VERSION_TLS_1_3);
    TLSConfiguration_setEventHandler(tls, tls_event, NULL);
    if (!TLSConfiguration_setOwnCertificateFromFile(tls, argv[4]) ||
        !TLSConfiguration_setOwnKeyFromFile(tls, argv[5], NULL) ||
        !TLSConfiguration_addCACertificateFromFile(tls, argv[6]) ||
        !TLSConfiguration_addCRLFromFile(tls, argv[7])) {
        TLSConfiguration_destroy(tls); IedServerConfig_destroy(config); IedModel_destroy(model); return 2;
    }
#endif
    IedServer server = IedServer_createWithConfig(model, tls, config);
    IedServerConfig_destroy(config);
    if (!server) {
#ifdef NG_REFERENCE_NATIVE_TLS
        TLSConfiguration_destroy(tls);
#endif
        IedModel_destroy(model); return 2;
    }
    IedServer_setLocalIpAddress(server, "127.0.0.1");
    IedServer_updateBooleanAttributeValue(server, status, true);
    IedServer_updateQuality(server, quality, QUALITY_VALIDITY_GOOD);
    IedServer_updateUTCTimeAttributeValue(server, time, 1700000000000ULL);
    IedServer_updateVisibleStringAttributeValue(server, ld_ns, "ActualLD:2007B");
    IedServer_updateVisibleStringAttributeValue(server, ln_ns, "ActualLN:2007B");
    IedServer_updateVisibleStringAttributeValue(server, data_ns, "ActualData:2007B");
    IedServer_updateVisibleStringAttributeValue(server, cdc_ns, "ActualCDC:2007B");
    if (control_profile) {
        IedServer_updateUnsignedAttributeValue(server, control_timeout, 1000);
        IedServer_updateInt32AttributeValue(server, control_model, 4);
    }
    if (hierarchy) {
        IedServer_updateVisibleStringAttributeValue(server, parent_ref, "ParentDomain");
        IedServer_updateVisibleStringAttributeValue(server, parent_ns, "ActualLD:2007B");
    }
    IedServer_updateVisibleStringAttributeValue(server, sub_ns[0], "ActualElementZero:2020A");
    IedServer_updateVisibleStringAttributeValue(server, sub_ns[1], "ActualElementOne:2020A");
    for (int index = 0; index < 3; index++) IedServer_updateFloatAttributeValue(server, values[index], (index + 1) * 1.25f);
    IedServer_start(server, (int)port);
    if (!IedServer_isRunning(server)) {
        IedServer_destroy(server); IedModel_destroy(model);
#ifdef NG_REFERENCE_NATIVE_TLS
        TLSConfiguration_destroy(tls);
#endif
        return 3;
    }
    signal(SIGINT, signal_received); signal(SIGTERM, signal_received); signal(SIGUSR1, signal_received);
    puts("READY"); fflush(stdout);
    while (running) {
        if (change_requested) {
            change_requested = 0;
            IedServer_lockDataModel(server);
            IedServer_updateBooleanAttributeValue(server, status, false);
            IedServer_updateFloatAttributeValue(server, values[0], 10.25f);
            IedServer_updateFloatAttributeValue(server, values[1], 20.5f);
            IedServer_unlockDataModel(server);
            puts("CHANGED"); fflush(stdout);
        }
        Thread_sleep(5);
    }
    IedServer_stop(server); IedServer_destroy(server); IedModel_destroy(model);
#ifdef NG_REFERENCE_NATIVE_TLS
    TLSConfiguration_destroy(tls);
#endif
    return 0;
}
