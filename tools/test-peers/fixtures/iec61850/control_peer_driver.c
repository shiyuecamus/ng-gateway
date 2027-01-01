/* Test-only application of the fixed libIEC61850 public control APIs. */
#include "iec61850_client.h"
#include "iec61850_common.h"
#include "iec61850_dynamic_model.h"
#include "iec61850_server.h"
#include "mms_client_connection.h"
#include "static_model.h"
#include "hal_thread.h"
#include "hal_time.h"
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile sig_atomic_t running = 1;
static IedServer control_server;
static uint32_t delayed_termination_ms;
static uint64_t delayed_operation_started;
static bool operate_many_mode;
static bool cancel_rejection_mode;
static bool operator_cancellation_mode;
static bool selection_rejection_mode;
static bool observe_control_effects;
static uint64_t normal_operation_started;
static DataAttribute* enhanced_sbo_class;
static DataAttribute* enhanced_sbo_timeout;
extern ReportControlBlock iedModel_GenericIO_LLN0_report0;
extern ReportControlBlock iedModel_GenericIO_LLN0_report1;

static void stop(int signal_number) {
    (void)signal_number;
    running = 0;
}

static void raw(void* parameter, uint8_t* message, int size, bool received) {
    (void)parameter;
    printf("%s=", received ? "received" : "sent");
    for (int index = 0; index < size; index++) printf("%02x", message[index]);
    putchar('\n');
    fflush(stdout);
}

static void rcb_event(void* parameter, ReportControlBlock* rcb,
    ClientConnection connection, IedServer_RCBEventType event,
    const char* parameter_name, MmsDataAccessError service_error) {
    (void)parameter;
    (void)rcb;
    (void)connection;
    (void)parameter_name;
    (void)service_error;
    if (delayed_termination_ms && event == RCB_EVENT_GET_PARAMETER) {
        printf("RCB_GET %llu\n", (unsigned long long)Hal_getTimeInMs());
        fflush(stdout);
    }
}

static ControlHandlerResult apply_control(ControlAction action, void* parameter,
    MmsValue* value, bool test) {
    if (test || MmsValue_getType(value) != MMS_BOOLEAN) {
        ControlAction_setError(action, CONTROL_ERROR_OPERATOR_TEST);
        ControlAction_setAddCause(action, ADD_CAUSE_INCONSISTENT_PARAMETERS);
        return CONTROL_RESULT_FAILED;
    }
    DataAttribute* output = (DataAttribute*)parameter;
    bool enabled = MmsValue_getBoolean(value);
    if (cancel_rejection_mode && output == IEDMODEL_GenericIO_GGIO1_SPCSO2_stVal && enabled) {
        uint64_t now = Hal_getTimeInMs();
        if (!normal_operation_started) normal_operation_started = now;
        if (now - normal_operation_started < 2500)
            return CONTROL_RESULT_WAITING;
        normal_operation_started = 0;
    }
    if (delayed_termination_ms &&
        ((output == IEDMODEL_GenericIO_GGIO1_SPCSO3_stVal && enabled) ||
         (output == IEDMODEL_GenericIO_GGIO1_SPCSO4_stVal && !enabled))) {
        uint64_t now = Hal_getTimeInMs();
        if (!delayed_operation_started) {
            delayed_operation_started = now;
            printf("CO_WAIT_START %llu\n", (unsigned long long)now);
            fflush(stdout);
        }
        if (now - delayed_operation_started < delayed_termination_ms)
            return CONTROL_RESULT_WAITING;
        delayed_operation_started = 0;
        printf("CO_WAIT_DONE %llu\n", (unsigned long long)now);
        fflush(stdout);
    }
    if (output == IEDMODEL_GenericIO_GGIO1_SPCSO4_stVal && !enabled) {
        ControlAction_setError(action, CONTROL_ERROR_OPERATOR_TEST);
        ControlAction_setAddCause(action, ADD_CAUSE_BLOCKED_BY_INTERLOCKING);
        if (observe_control_effects) {
            printf("SPCSO4 rejected 0 %d\n", IedServer_getBooleanAttributeValue(control_server, output));
            fflush(stdout);
        }
        return CONTROL_RESULT_FAILED;
    }
    if (operate_many_mode && output == IEDMODEL_GenericIO_GGIO1_SPCSO2_stVal && !enabled) {
        ControlAction_setError(action, CONTROL_ERROR_OPERATOR_TEST);
        ControlAction_setAddCause(action, ADD_CAUSE_BLOCKED_BY_INTERLOCKING);
        return CONTROL_RESULT_FAILED;
    }
    IedServer_updateBooleanAttributeValue(control_server, output, enabled);
    if (observe_control_effects && output == IEDMODEL_GenericIO_GGIO1_SPCSO4_stVal) {
        printf("SPCSO4 applied %d %d\n", enabled, IedServer_getBooleanAttributeValue(control_server, output));
        fflush(stdout);
    }
    return CONTROL_RESULT_OK;
}

static CheckHandlerResult check_control(ControlAction action, void* parameter,
    MmsValue* value, bool test, bool interlock_check) {
    (void)interlock_check;
    if (parameter == IEDMODEL_GenericIO_GGIO1_SPCSO3 &&
        (!test && MmsValue_getType(value) == MMS_BOOLEAN && !MmsValue_getBoolean(value))) {
        ControlAction_setError(action, CONTROL_ERROR_OPERATOR_TEST);
        ControlAction_setAddCause(action, ADD_CAUSE_BLOCKED_BY_INTERLOCKING);
        return CONTROL_OBJECT_ACCESS_DENIED;
    }
    if (selection_rejection_mode && parameter == IEDMODEL_GenericIO_GGIO1_SPCSO4 &&
        ControlAction_isSelect(action) && !test && MmsValue_getType(value) == MMS_BOOLEAN &&
        !MmsValue_getBoolean(value)) {
        ControlAction_setError(action, CONTROL_ERROR_OPERATOR_TEST);
        ControlAction_setAddCause(action, ADD_CAUSE_BLOCKED_BY_INTERLOCKING);
        return CONTROL_OBJECT_ACCESS_DENIED;
    }
    return CONTROL_ACCEPTED;
}

static int serve(const char* edition, int port, uint32_t delay_ms,
    bool operate_many, bool reject_cancel_during_operate) {
    delayed_termination_ms = delay_ms;
    operate_many_mode = operate_many;
    cancel_rejection_mode = reject_cancel_during_operate;
    if (operate_many) {
        enhanced_sbo_class = DataAttribute_create("sboClass",
            (ModelNode*)IEDMODEL_GenericIO_GGIO1_SPCSO4,
            IEC61850_ENUMERATED, IEC61850_FC_CF, 0, 0, 0);
        if (!enhanced_sbo_class) return 2;
    }
    if (operator_cancellation_mode) {
        enhanced_sbo_timeout = DataAttribute_create("sboTimeout",
            (ModelNode*)IEDMODEL_GenericIO_GGIO1_SPCSO4,
            IEC61850_INT32U, IEC61850_FC_CF, 0, 0, 0);
        if (!enhanced_sbo_timeout) return 2;
    }
    uint8_t report_options = RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP |
        RPT_OPT_REASON_FOR_INCLUSION | RPT_OPT_DATA_SET |
        RPT_OPT_DATA_REFERENCE | RPT_OPT_CONF_REV;
    iedModel_GenericIO_LLN0_report0.options = report_options;
    iedModel_GenericIO_LLN0_report1.options = report_options;
    IedServerConfig config = IedServerConfig_create();
    if (!config) return 2;
    if (!strcmp(edition, "ed1")) IedServerConfig_setEdition(config, IEC_61850_EDITION_1);
    else if (!strcmp(edition, "ed2")) IedServerConfig_setEdition(config, IEC_61850_EDITION_2);
    else if (!strcmp(edition, "ed21")) IedServerConfig_setEdition(config, IEC_61850_EDITION_2_1);
    else { IedServerConfig_destroy(config); return 2; }
    control_server = IedServer_createWithConfig(&iedModel, NULL, config);
    IedServerConfig_destroy(config);
    if (!control_server) return 2;
    if (operate_many)
        IedServer_updateInt32AttributeValue(control_server,
            IEDMODEL_GenericIO_GGIO1_SPCSO2_sboClass, 1);
    if (operator_cancellation_mode) {
        IedServer_updateUnsignedAttributeValue(control_server,
            IEDMODEL_GenericIO_GGIO1_SPCSO2_sboTimeout, 30000);
        IedServer_updateUnsignedAttributeValue(control_server,
            enhanced_sbo_timeout, 30000);
    }
    if (operate_many)
        IedServer_updateInt32AttributeValue(control_server, enhanced_sbo_class, 1);
    if (delay_ms) IedServer_setRCBEventHandler(control_server, rcb_event, NULL);
    IedServer_setLocalIpAddress(control_server, "127.0.0.1");
    DataObject* objects[] = {
        IEDMODEL_GenericIO_GGIO1_SPCSO1, IEDMODEL_GenericIO_GGIO1_SPCSO2,
        IEDMODEL_GenericIO_GGIO1_SPCSO3, IEDMODEL_GenericIO_GGIO1_SPCSO4
    };
    DataAttribute* outputs[] = {
        IEDMODEL_GenericIO_GGIO1_SPCSO1_stVal, IEDMODEL_GenericIO_GGIO1_SPCSO2_stVal,
        IEDMODEL_GenericIO_GGIO1_SPCSO3_stVal, IEDMODEL_GenericIO_GGIO1_SPCSO4_stVal
    };
    for (size_t index = 0; index < sizeof(objects) / sizeof(objects[0]); index++)
        IedServer_setControlHandler(control_server, objects[index], apply_control, outputs[index]);
    IedServer_setPerformCheckHandler(control_server, IEDMODEL_GenericIO_GGIO1_SPCSO3,
        check_control, IEDMODEL_GenericIO_GGIO1_SPCSO3);
    if (selection_rejection_mode)
        IedServer_setPerformCheckHandler(control_server, IEDMODEL_GenericIO_GGIO1_SPCSO4,
            check_control, IEDMODEL_GenericIO_GGIO1_SPCSO4);
    IedServer_start(control_server, port);
    if (!IedServer_isRunning(control_server)) { IedServer_destroy(control_server); return 3; }
    signal(SIGINT, stop);
    signal(SIGTERM, stop);
    puts("READY");
    fflush(stdout);
    while (running) Thread_sleep(5);
    IedServer_stop(control_server);
    IedServer_destroy(control_server);
    return 0;
}

static void termination(void* parameter, ControlObjectClient control) {
    int* count = (int*)parameter;
    LastApplError error = ControlObjectClient_getLastApplError(control);
    (*count)++;
    fprintf(stderr, "termination=%d error=%d addCause=%d\n", *count, error.error, error.addCause);
}

static int capture(int port) {
    IedConnection connection = IedConnection_create();
    if (!connection) return 2;
    MmsConnection_setRawMessageHandler(IedConnection_getMmsConnection(connection), raw, NULL);
    IedClientError error = IED_ERROR_OK;
    IedConnection_connect(connection, &error, "127.0.0.1", port);
    if (error != IED_ERROR_OK) { IedConnection_destroy(connection); return 3; }
    int terminations = 0;
    int status = 0;
    for (int index = 1; index <= 4; index++) {
        char reference[80];
        int written = snprintf(reference, sizeof(reference), "simpleIOGenericIO/GGIO1.SPCSO%d", index);
        if (written < 0 || (size_t)written >= sizeof(reference)) { status = 4; break; }
        ControlObjectClient control = ControlObjectClient_create(reference, connection);
        if (!control) { status = 5; break; }
        ControlObjectClient_setOrigin(control, "ng-gateway-lab", 3);
        ControlObjectClient_setCommandTerminationHandler(control, termination, &terminations);
        MmsValue* value = MmsValue_newBoolean(true);
        if (!value) { ControlObjectClient_destroy(control); status = 6; break; }
        printf("stage=model%d\n", index); fflush(stdout);
        bool selected = index == 2 ? ControlObjectClient_select(control) :
            index == 4 ? ControlObjectClient_selectWithValue(control, value) : true;
        bool operated = selected && ControlObjectClient_operate(control, value, 0);
        MmsValue_delete(value);
        Thread_sleep(200);
        if (!operated) status = 7;
        if (index == 3 && status == 0) {
            value = MmsValue_newBoolean(false);
            if (!value) status = 8;
            else {
                printf("stage=negative-response\n"); fflush(stdout);
                bool service_result = ControlObjectClient_operate(control, value, 0);
                fprintf(stderr, "negative_operate_client_result=%d\n", service_result);
                MmsValue_delete(value);
                Thread_sleep(200);
            }
        }
        if (index == 4 && status == 0) {
            value = MmsValue_newBoolean(false);
            if (!value) status = 8;
            else {
                printf("stage=negative-termination\n"); fflush(stdout);
                selected = ControlObjectClient_selectWithValue(control, value);
                operated = selected && ControlObjectClient_operate(control, value, 0);
                MmsValue_delete(value);
                Thread_sleep(200);
                if (!operated) status = 9;
            }
        }
        if (index == 2 && status == 0) {
            printf("stage=normal-cancel\n"); fflush(stdout);
            selected = ControlObjectClient_select(control);
            if (!selected || !ControlObjectClient_cancel(control)) status = 10;
        }
        if (index == 4 && status == 0) {
            value = MmsValue_newBoolean(true);
            if (!value) status = 11;
            else {
                printf("stage=enhanced-cancel\n"); fflush(stdout);
                selected = ControlObjectClient_selectWithValue(control, value);
                if (!selected || !ControlObjectClient_cancel(control)) status = 12;
                MmsValue_delete(value);
            }
        }
        ControlObjectClient_destroy(control);
        if (status) break;
    }
    IedConnection_close(connection);
    IedConnection_destroy(connection);
    fprintf(stderr, "captured_terminations=%d\n", terminations);
    return status;
}

int main(int argc, char** argv) {
    if (argc == 4 && !strcmp(argv[1], "server-effects")) {
        observe_control_effects = true;
        return serve(argv[2], atoi(argv[3]), 0, false, false);
    }
    if (argc == 4 && !strcmp(argv[1], "server-select-rejected")) {
        selection_rejection_mode = true;
        return serve(argv[2], atoi(argv[3]), 0, false, false);
    }
    if (argc == 4 && !strcmp(argv[1], "server")) return serve(argv[2], atoi(argv[3]), 0, false, false);
    if (argc == 4 && !strcmp(argv[1], "server-delayed")) return serve(argv[2], atoi(argv[3]), 2500, false, false);
    if (argc == 4 && !strcmp(argv[1], "server-operate-many")) return serve(argv[2], atoi(argv[3]), 0, true, false);
    if (argc == 4 && !strcmp(argv[1], "server-operator-cancel")) {
        operator_cancellation_mode = true;
        return serve(argv[2], atoi(argv[3]), 0, false, false);
    }
    if (argc == 4 && !strcmp(argv[1], "server-operate-many-cancel-rejected"))
        return serve(argv[2], atoi(argv[3]), 0, true, true);
    if (argc == 3 && !strcmp(argv[1], "capture")) return capture(atoi(argv[2]));
    return 2;
}
