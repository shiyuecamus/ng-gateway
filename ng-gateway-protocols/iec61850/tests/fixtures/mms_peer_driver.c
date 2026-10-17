/* Test-only application of public libIEC61850 v1.6.1 APIs, never product source. */
#include "mms_value.h"
#include "mms_client_connection.h"
#include "iec61850_client.h"
#include "iec61850_dynamic_model.h"
#include "iec61850_cdc.h"
#include "iec61850_server.h"
#include "static_model.h"
#include "hal_thread.h"
#include "hal_time.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <signal.h>
extern ReportControlBlock iedModel_Device1_LLN0_report0;
static volatile sig_atomic_t running = 1;
static volatile sig_atomic_t overflow_burst = 0;
static volatile sig_atomic_t segment_change_requested = 0;
static void stop(int signum) { (void)signum; running = 0; }
static void start_overflow_burst(int signum) { (void)signum; overflow_burst = 1; }
static void stop_overflow_burst(int signum) { (void)signum; overflow_burst = 0; }
static void request_segment_change(int signum) { (void)signum; segment_change_requested = 1; }
static void hex(const uint8_t* bytes, int size) { for(int i=0;i<size;i++) printf("%02x",bytes[i]); putchar('\n'); fflush(stdout); }
static void raw(void* parameter, uint8_t* message, int size, bool received) { (void)parameter; printf("%s=",received?"received":"sent"); hex(message,size); }
static int emit(const char* name, MmsValue* value) {
    if(!value) return 2;
    int length=MmsValue_encodeMmsData(value,NULL,0,false);
    if(length<=0 || length>65536) { MmsValue_delete(value); return 3; }
    uint8_t* bytes=malloc((size_t)length); if(!bytes) { MmsValue_delete(value); return 4; }
    int actual=MmsValue_encodeMmsData(value,bytes,0,true); if(actual!=length) { free(bytes); MmsValue_delete(value); return 5; }
    printf("%s=",name); hex(bytes,length); free(bytes); MmsValue_delete(value); return 0;
}
static MmsDataAccessError read_access(LogicalDevice* ld, LogicalNode* ln, DataObject* object, FunctionalConstraint fc, ClientConnection connection, void* parameter) {
    (void)ld;(void)object;(void)fc;(void)connection;(void)parameter;
    return !strcmp(ln->name,"MMXU1") ? DATA_ACCESS_ERROR_OBJECT_ACCESS_DENIED : DATA_ACCESS_ERROR_SUCCESS;
}
static bool directory_access(void* parameter, ClientConnection connection, IedServer_DirectoryCategory category, LogicalDevice* ld) {
    (void)parameter;(void)connection;(void)ld;
    return category != DIRECTORY_CAT_LD_LIST;
}
static void report_received(void* parameter, ClientReport report) {
    int* count = parameter;
    *count += 1;
    fprintf(stderr, "report_received=%d rpt_id=%s\n", *count, ClientReport_getRptId(report));
}
int main(int argc,char** argv) {
    if(argc==2 && !strcmp(argv[1],"values")) {
        Quality validity=QUALITY_VALIDITY_INVALID; if(emit("quality_invalid",Quality_toMmsValue(&validity,NULL)))return 2;
        validity=QUALITY_VALIDITY_RESERVED; if(emit("quality_reserved",Quality_toMmsValue(&validity,NULL)))return 2;
        validity=QUALITY_VALIDITY_QUESTIONABLE; if(emit("quality_questionable",Quality_toMmsValue(&validity,NULL)))return 2;
        if(emit("boolean",MmsValue_newBoolean(true))) return 2;
        if(emit("int64_min",MmsValue_newIntegerFromInt64(INT64_MIN))) return 2;
        if(emit("uint32_max",MmsValue_newUnsignedFromUint32(UINT32_MAX))) return 2;
        if(emit("float_negative_zero",MmsValue_newFloat(-0.0f))) return 2;
        if(emit("double_one",MmsValue_newDouble(1.0))) return 2;
        MmsValue* bits=MmsValue_newBitString(13); if(!bits)return 2; MmsValue_setBitStringBit(bits,0,true);MmsValue_setBitStringBit(bits,12,true); if(emit("bits13",bits))return 2;
        if(emit("visible",MmsValue_newVisibleString("PhaseA")))return 2;
        if(emit("unicode",MmsValue_newMmsString("\xe7\x94\xb5\xe6\xb5\x81")))return 2;
        MmsValue* structure=MmsValue_createEmptyStructure(2);if(!structure)return 2;MmsValue_setElement(structure,0,MmsValue_newBoolean(false));MmsValue_setElement(structure,1,MmsValue_newIntegerFromInt8(-7));if(emit("structure",structure))return 2;
        MmsValue* array=MmsValue_createEmptyArray(2);if(!array)return 2;MmsValue_setElement(array,0,MmsValue_newFloat(1.0f));MmsValue_setElement(array,1,MmsValue_newFloat(2.0f));if(emit("array",array))return 2;
        const uint8_t time[8]={0x65,0,0,1,0xff,0xff,0xfe,0xa7};MmsValue* utc=MmsValue_newUtcTime(0);if(!utc)return 2;MmsValue_setUtcTimeByBuffer(utc,time);if(emit("utc",utc))return 2;
        return emit("access_denied",MmsValue_newDataAccessError(DATA_ACCESS_ERROR_OBJECT_ACCESS_DENIED));
    }
    if(argc==3 && !strcmp(argv[1],"roundtrip")) {
        size_t digits=strlen(argv[2]);if(!digits || digits%2 || digits>131072)return 2;int size=(int)(digits/2);uint8_t* bytes=malloc((size_t)size);if(!bytes)return 2;
        for(int i=0;i<size;i++){unsigned value;if(sscanf(argv[2]+i*2,"%2x",&value)!=1){free(bytes);return 2;}bytes[i]=(uint8_t)value;}
        int end=0;MmsValue* value=MmsValue_decodeMmsDataMaxRecursion(bytes,0,size,&end,32);free(bytes);if(!value || end!=size){if(value)MmsValue_delete(value);return 3;}return emit("roundtrip",value);
    }
    if (argc == 3 && (!strcmp(argv[1], "server") || !strcmp(argv[1], "server-hidden") ||
                      !strcmp(argv[1], "server-parameter") ||
                      !strcmp(argv[1], "server-parameter-ed1") ||
                      !strcmp(argv[1], "server-parameter-ed21") ||
                      !strcmp(argv[1], "server-stream-parameter") ||
                      !strcmp(argv[1], "server-stream-parameter-ed1") ||
                      !strcmp(argv[1], "server-stream-parameter-ed21") ||
                      !strcmp(argv[1], "server-report") || !strcmp(argv[1], "server-ed1") ||
                      !strcmp(argv[1], "server-ed21") || !strcmp(argv[1], "server-report-ed1") ||
                      !strcmp(argv[1], "server-report-ed21") ||
                      !strcmp(argv[1], "server-stream-ed1") ||
                      !strcmp(argv[1], "server-stream-ed2") ||
                      !strcmp(argv[1], "server-stream-ed21") ||
                      !strcmp(argv[1], "server-segment-ed1") ||
                      !strcmp(argv[1], "server-segment-ed2") ||
                      !strcmp(argv[1], "server-segment-ed21") ||
                      !strcmp(argv[1], "server-segment-stream-ed1") ||
                      !strcmp(argv[1], "server-segment-stream-ed2") ||
                      !strcmp(argv[1], "server-segment-stream-ed21") ||
                      !strcmp(argv[1], "server-segment-buffered-ed1") ||
                      !strcmp(argv[1], "server-segment-buffered-ed2") ||
                      !strcmp(argv[1], "server-segment-buffered-ed21") ||
                      !strcmp(argv[1], "server-segment-buffered-stream-ed1") ||
                      !strcmp(argv[1], "server-segment-buffered-stream-ed2") ||
                      !strcmp(argv[1], "server-segment-buffered-stream-ed21") ||
                      !strcmp(argv[1], "server-segment-buffered-overflow-ed1") ||
                      !strcmp(argv[1], "server-segment-buffered-overflow-ed2") ||
                      !strcmp(argv[1], "server-segment-buffered-overflow-ed21") ||
                      !strcmp(argv[1], "server-urcb-no-gi-ed1") ||
                      !strcmp(argv[1], "server-urcb-no-gi-ed2") ||
                      !strcmp(argv[1], "server-urcb-no-gi-ed21"))) {
        IedServerConfig config = IedServerConfig_create();
        if (!config) return 2;
        if (!strcmp(argv[1], "server-ed1") || !strcmp(argv[1], "server-report-ed1") ||
            !strcmp(argv[1], "server-parameter-ed1") ||
            !strcmp(argv[1], "server-stream-parameter-ed1") ||
            !strcmp(argv[1], "server-stream-ed1") ||
            !strcmp(argv[1], "server-segment-ed1") ||
            !strcmp(argv[1], "server-segment-stream-ed1") ||
            !strcmp(argv[1], "server-segment-buffered-ed1") ||
            !strcmp(argv[1], "server-segment-buffered-stream-ed1") ||
            !strcmp(argv[1], "server-segment-buffered-overflow-ed1") ||
            !strcmp(argv[1], "server-urcb-no-gi-ed1"))
            IedServerConfig_setEdition(config, IEC_61850_EDITION_1);
        if (!strcmp(argv[1], "server-ed21") || !strcmp(argv[1], "server-report-ed21") ||
            !strcmp(argv[1], "server-parameter-ed21") ||
            !strcmp(argv[1], "server-stream-parameter-ed21") ||
            !strcmp(argv[1], "server-stream-ed21") ||
            !strcmp(argv[1], "server-segment-ed21") ||
            !strcmp(argv[1], "server-segment-stream-ed21") ||
            !strcmp(argv[1], "server-segment-buffered-ed21") ||
            !strcmp(argv[1], "server-segment-buffered-stream-ed21") ||
            !strcmp(argv[1], "server-segment-buffered-overflow-ed21") ||
            !strcmp(argv[1], "server-urcb-no-gi-ed21"))
            IedServerConfig_setEdition(config, IEC_61850_EDITION_2_1);
        bool urcb_no_gi = strstr(argv[1], "server-urcb-no-gi-") == argv[1];
        bool stream_mode = strstr(argv[1], "server-stream-") == argv[1];
        bool segment_mode = strstr(argv[1], "server-segment-") == argv[1];
        bool segment_stream_mode = strstr(argv[1], "server-segment-stream-") == argv[1] ||
            strstr(argv[1], "server-segment-buffered-stream-") == argv[1];
        bool segment_buffered_mode = strstr(argv[1], "server-segment-buffered-") == argv[1];
        bool overflow_mode = strstr(argv[1], "server-segment-buffered-overflow-") == argv[1];
        bool parameter_mode = strstr(argv[1], "parameter") != NULL;
        if (overflow_mode) IedServerConfig_setReportBufferSize(config, 4096);
        DataAttribute* parameter = NULL;
        if (parameter_mode) {
            DataObject* setpoint = CDC_ING_create("Setpoint", (ModelNode*) &iedModel_Device1_LLN0, 0);
            if (!setpoint) return 2;
            parameter = (DataAttribute*) ModelNode_getChild((ModelNode*) setpoint, "setVal");
            if (!parameter) return 2;
        }
        DataAttribute* blobs[9] = {0};
        if (segment_mode) {
            DataSet* data_set = DataSet_create("segmented", &iedModel_Device1_LLN0);
            DataObject* object = DataObject_create("SegBlob", (ModelNode*) &iedModel_Device1_LLN0, 0);
            if (!data_set || !object || !DataSetEntry_create(data_set, "LLN0$ST$Mod$q", -1, NULL)) return 2;
            for (size_t i = 0; i < sizeof(blobs) / sizeof(blobs[0]); i++) {
                char name[16];
                char reference[40];
                if (snprintf(name, sizeof(name), "b%zu", i) < 0 ||
                    snprintf(reference, sizeof(reference), "LLN0$ST$SegBlob$b%zu", i) < 0) return 2;
                blobs[i] = DataAttribute_create(name, (ModelNode*) object, IEC61850_VISIBLE_STRING_255,
                    IEC61850_FC_ST, TRG_OPT_DATA_CHANGED, 0, 0);
                if (!blobs[i] || !DataSetEntry_create(data_set, reference, -1, NULL)) return 2;
            }
            if (!ReportControlBlock_create(
                    "segURCB", &iedModel_Device1_LLN0, "LLN0$RP$segURCB", false,
                    "segmented", 1, TRG_OPT_DATA_CHANGED | TRG_OPT_QUALITY_CHANGED |
                        TRG_OPT_INTEGRITY | TRG_OPT_GI,
                    RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP | RPT_OPT_REASON_FOR_INCLUSION |
                        RPT_OPT_DATA_SET | RPT_OPT_CONF_REV | RPT_OPT_DATA_REFERENCE,
                    segment_stream_mode ? 50 : 0, 900000)) return 2;
            if (segment_buffered_mode && !ReportControlBlock_create(
                    "segBRCB", &iedModel_Device1_LLN0, "LLN0$RP$segBRCB", true,
                    "segmented", 1, TRG_OPT_DATA_CHANGED | TRG_OPT_QUALITY_CHANGED |
                        TRG_OPT_INTEGRITY | TRG_OPT_GI,
                    RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP | RPT_OPT_REASON_FOR_INCLUSION |
                        RPT_OPT_DATA_SET | RPT_OPT_CONF_REV | RPT_OPT_DATA_REFERENCE |
                        RPT_OPT_BUFFER_OVERFLOW | RPT_OPT_ENTRY_ID,
                    segment_stream_mode ? 50 : 0, 900000)) return 2;
        }
        if (stream_mode)
            iedModel_Device1_LLN0_report0.trgOps |= TRG_OPT_QUALITY_CHANGED;
        ReportControlBlock* urcb = ReportControlBlock_create(
            "unbufEV1", &iedModel_Device1_LLN0, "LLN0$RP$urcbEV1", false,
            "dataset1", 1,
            TRG_OPT_DATA_CHANGED | TRG_OPT_INTEGRITY |
                (stream_mode ? TRG_OPT_QUALITY_CHANGED : 0) | (urcb_no_gi ? 0 : TRG_OPT_GI),
            RPT_OPT_SEQ_NUM | RPT_OPT_TIME_STAMP | RPT_OPT_REASON_FOR_INCLUSION |
                RPT_OPT_DATA_SET | RPT_OPT_CONF_REV,
            50, 900000);
        if (!urcb) {
            IedServerConfig_destroy(config);
            return 2;
        }
        IedServer server = IedServer_createWithConfig(&iedModel, NULL, config);
        IedServerConfig_destroy(config);
        if (!server) return 2;
        IedServer_setLocalIpAddress(server, "127.0.0.1");
        if (strncmp(argv[1], "server-report", strlen("server-report")) && !stream_mode && !segment_mode && !urcb_no_gi)
            IedServer_setReadAccessHandler(server, read_access, NULL);
        IedServer_setWriteAccessPolicy(server, IEC61850_FC_CF, ACCESS_POLICY_ALLOW);
        if (parameter_mode) {
            IedServer_setWriteAccessPolicy(server, IEC61850_FC_SP, ACCESS_POLICY_ALLOW);
            IedServer_updateInt32AttributeValue(server, parameter, 0);
        }
        if (!strcmp(argv[1], "server-hidden"))
            IedServer_setDirectoryAccessHandler(server, directory_access, NULL);
        IedServer_start(server, atoi(argv[2]));
        if (!IedServer_isRunning(server)) {
            IedServer_destroy(server);
            return 3;
        }
        if (segment_mode) {
            char long_value[181];
            char short_value[] = "S";
            memset(long_value, 'S', sizeof(long_value) - 1);
            long_value[sizeof(long_value) - 1] = '\0';
            char* initial_value = segment_stream_mode ? short_value : long_value;
            IedServer_lockDataModel(server);
            for (size_t i = 0; i < sizeof(blobs) / sizeof(blobs[0]); i++)
                IedServer_updateVisibleStringAttributeValue(server, blobs[i], initial_value);
            IedServer_unlockDataModel(server);
        }
        signal(SIGINT, stop);
        signal(SIGTERM, stop);
        if (overflow_mode) {
            signal(SIGUSR1, start_overflow_burst);
            signal(SIGUSR2, stop_overflow_burst);
        }
        else if (segment_stream_mode) {
            signal(SIGUSR1, request_segment_change);
        }
        puts("READY");
        fflush(stdout);
        unsigned ticks = 0;
        bool invalid = false;
        bool first_segment_change = true;
        while (running) {
            Thread_sleep(5);
            if (overflow_mode && overflow_burst) {
                char long_value[181];
                invalid = !invalid;
                memset(long_value, invalid ? 'T' : 'S', sizeof(long_value) - 1);
                long_value[sizeof(long_value) - 1] = '\0';
                IedServer_lockDataModel(server);
                IedServer_updateQuality(server, IEDMODEL_Device1_LLN0_Mod_q,
                    invalid ? QUALITY_VALIDITY_INVALID : QUALITY_VALIDITY_GOOD);
                for (size_t i = 0; i < sizeof(blobs) / sizeof(blobs[0]); i++)
                    IedServer_updateVisibleStringAttributeValue(server, blobs[i], long_value);
                IedServer_unlockDataModel(server);
                continue;
            }
            bool change = false;
            if (segment_stream_mode && segment_change_requested) {
                segment_change_requested = 0;
                change = true;
            }
            else if (stream_mode || (segment_stream_mode && !first_segment_change)) {
                if (++ticks == 60) {
                    ticks = 0;
                    change = true;
                }
            }
            if (change) {
                ticks = 0;
                invalid = !invalid;
                first_segment_change = false;
                IedServer_lockDataModel(server);
                IedServer_updateQuality(server, IEDMODEL_Device1_LLN0_Mod_q,
                    invalid ? QUALITY_VALIDITY_INVALID : QUALITY_VALIDITY_GOOD);
                if (segment_stream_mode) {
                    char long_value[181];
                    memset(long_value, invalid ? 'T' : 'S', sizeof(long_value) - 1);
                    long_value[sizeof(long_value) - 1] = '\0';
                    for (size_t i = 0; i < sizeof(blobs) / sizeof(blobs[0]); i++)
                        IedServer_updateVisibleStringAttributeValue(server, blobs[i], long_value);
                }
                else {
                    IedServer_updateQuality(server, IEDMODEL_Device1_MMXU1_Mod_q,
                        invalid ? QUALITY_VALIDITY_INVALID : QUALITY_VALIDITY_GOOD);
                    IedServer_updateUTCTimeAttributeValue(server,
                        IEDMODEL_Device1_LLN0_Mod_t, Hal_getTimeInMs());
                }
                IedServer_unlockDataModel(server);
            }
        }
        fprintf(stderr, "SHUTDOWN_BEFORE_STOP open_connections=%d\n",
            IedServer_getNumberOfOpenConnections(server));
        fflush(stderr);
        IedServer_stop(server);
        fputs("SHUTDOWN_AFTER_STOP\n", stderr);
        fflush(stderr);
        IedServer_destroy(server);
        return 0;
    }
    if(argc==3 && !strcmp(argv[1],"capture")) {
        MmsConnection connection=MmsConnection_create(); if(!connection)return 2;MmsConnection_setRawMessageHandler(connection,raw,NULL);MmsConnection_setRequestTimeout(connection,2000);
        MmsError error=MMS_ERROR_NONE;bool ok=MmsConnection_connect(connection,&error,"127.0.0.1",atoi(argv[2]));if(!ok){MmsConnection_destroy(connection);return 3;}
        LinkedList names=MmsConnection_getDomainNames(connection,&error);if(names)LinkedList_destroy(names);
        MmsVariableSpecification* spec=MmsConnection_getVariableAccessAttributes(connection,&error,"SampleIEDDevice1","LLN0$ST$Mod");if(spec)MmsVariableSpecification_destroy(spec);
        MmsValue* value=MmsConnection_readVariable(connection,&error,"SampleIEDDevice1","LLN0$ST$Mod");if(value)MmsValue_delete(value);
        value=MmsConnection_readVariable(connection,&error,"SampleIEDDevice1","no_such_variable");if(value)MmsValue_delete(value);
        MmsConnection_close(connection);MmsConnection_destroy(connection);return 0;
    }
    if (argc == 3 && !strcmp(argv[1], "capture-r1")) {
        MmsConnection connection = MmsConnection_create();
        if (!connection) return 2;
        MmsConnection_setRawMessageHandler(connection, raw, NULL);
        MmsConnection_setRequestTimeout(connection, 2000);
        MmsError error = MMS_ERROR_NONE;
        if (!MmsConnection_connect(connection, &error, "127.0.0.1", atoi(argv[2]))) {
            MmsConnection_destroy(connection);
            return 3;
        }
        int status = 0;
        bool deletable = false;
        puts("stage=dataset_directory");
        fflush(stdout);
        LinkedList members = MmsConnection_readNamedVariableListDirectory(
            connection, &error, "SampleIEDDevice1", "LLN0$dataset1", &deletable);
        bool found_members = members != NULL;
        if (members)
            LinkedList_destroyDeep(members,
                (LinkedListValueDeleteFunction)MmsVariableAccessSpecification_destroy);
        if (!found_members || error != MMS_ERROR_NONE || deletable) {
            status = 4;
            goto finish_capture_r1;
        }
        puts("stage=dataset_read");
        fflush(stdout);
        MmsValue* data = MmsConnection_readNamedVariableListValues(
            connection, &error, "SampleIEDDevice1", "LLN0$dataset1", false);
        bool has_data = data != NULL;
        if (data) MmsValue_delete(data);
        if (!has_data || error != MMS_ERROR_NONE) {
            status = 5;
            goto finish_capture_r1;
        }
        puts("stage=dataset_read_with_specification");
        fflush(stdout);
        data = MmsConnection_readNamedVariableListValues(
            connection, &error, "SampleIEDDevice1", "LLN0$dataset1", true);
        has_data = data != NULL;
        if (data) MmsValue_delete(data);
        if (!has_data || error != MMS_ERROR_NONE) {
            status = 5;
            goto finish_capture_r1;
        }
        puts("stage=write_config");
        fflush(stdout);
        MmsValue* value = MmsValue_newIntegerFromInt32(1);
        if (!value) {
            status = 6;
            goto finish_capture_r1;
        }
        MmsDataAccessError result = MmsConnection_writeVariable(
            connection, &error, "SampleIEDDevice1", "LLN0$CF$Mod$ctlModel", value);
        MmsValue_delete(value);
        fprintf(stderr, "write_config_status=%d mms_error=%d\n", result, error);
        if (error != MMS_ERROR_NONE || result != DATA_ACCESS_ERROR_SUCCESS) {
            status = 7;
            goto finish_capture_r1;
        }
        puts("stage=write_rejected");
        fflush(stdout);
        value = MmsValue_newIntegerFromInt32(1);
        if (!value) {
            status = 8;
            goto finish_capture_r1;
        }
        result = MmsConnection_writeVariable(
            connection, &error, "SampleIEDDevice1", "LLN0$ST$Mod$q", value);
        MmsValue_delete(value);
        fprintf(stderr, "write_rejected_status=%d mms_error=%d\n", result, error);
        if (result != DATA_ACCESS_ERROR_TYPE_INCONSISTENT) status = 9;
finish_capture_r1:
        MmsConnection_close(connection);
        MmsConnection_destroy(connection);
        return status;
    }
    if (argc == 3 && (!strcmp(argv[1], "capture-report") ||
                      !strcmp(argv[1], "capture-urcb") ||
                      !strcmp(argv[1], "capture-rcb-lifecycle") ||
                      !strcmp(argv[1], "capture-urcb-lifecycle") ||
                      !strcmp(argv[1], "capture-urcb-enable-gi"))) {
        IedConnection connection = IedConnection_create();
        if (!connection) return 2;
        MmsConnection_setRawMessageHandler(IedConnection_getMmsConnection(connection), raw, NULL);
        IedClientError error = IED_ERROR_OK;
        IedConnection_connect(connection, &error, "127.0.0.1", atoi(argv[2]));
        if (error != IED_ERROR_OK) {
            IedConnection_destroy(connection);
            return 3;
        }
        bool unbuffered = !strcmp(argv[1], "capture-urcb") ||
            !strcmp(argv[1], "capture-urcb-lifecycle") ||
            !strcmp(argv[1], "capture-urcb-enable-gi");
        bool lifecycle = !strcmp(argv[1], "capture-rcb-lifecycle") ||
            !strcmp(argv[1], "capture-urcb-lifecycle") ||
            !strcmp(argv[1], "capture-urcb-enable-gi");
        bool enable_gi = !strcmp(argv[1], "capture-urcb-enable-gi");
        const char* reference = unbuffered ? "SampleIEDDevice1/LLN0.RP.unbufEV1" :
            "SampleIEDDevice1/LLN0.BR.LLN0_Events_BuffRep01";
        const char* item = unbuffered ? "LLN0$RP$unbufEV1" :
            "LLN0$BR$LLN0_Events_BuffRep01";
        puts("stage=rcb_attributes");
        fflush(stdout);
        MmsError mms_error = MMS_ERROR_NONE;
        MmsVariableSpecification* specification = MmsConnection_getVariableAccessAttributes(
            IedConnection_getMmsConnection(connection), &mms_error,
            "SampleIEDDevice1", item);
        bool has_specification = specification != NULL;
        if (specification) MmsVariableSpecification_destroy(specification);
        if (!has_specification || mms_error != MMS_ERROR_NONE) {
            IedConnection_close(connection);
            IedConnection_destroy(connection);
            return 4;
        }
        puts("stage=rcb_read");
        fflush(stdout);
        ClientReportControlBlock rcb = IedConnection_getRCBValues(connection, &error, reference, NULL);
        if (!rcb || error != IED_ERROR_OK) {
            fprintf(stderr, "get_rcb_error=%d\n", error);
            IedConnection_close(connection);
            IedConnection_destroy(connection);
            return 4;
        }
        int reports = 0;
        IedConnection_installReportHandler(connection, reference,
            ClientReportControlBlock_getRptId(rcb), report_received, &reports);
        if (ClientReportControlBlock_hasResvTms(rcb)) {
            ClientReportControlBlock_setResvTms(rcb, 60);
            IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_RESV_TMS, true);
        } else if (!ClientReportControlBlock_isBuffered(rcb)) {
            ClientReportControlBlock_setResv(rcb, true);
            IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_RESV, true);
        }
        fprintf(stderr, "reserve_rcb_error=%d\n", error);
        if (error != IED_ERROR_OK) {
            ClientReportControlBlock_destroy(rcb);
            IedConnection_close(connection);
            IedConnection_destroy(connection);
            return 5;
        }
        if (lifecycle) {
            puts("stage=rcb_reservation_read");
            fflush(stdout);
            ClientReportControlBlock refreshed = IedConnection_getRCBValues(
                connection, &error, reference, NULL);
            if (!refreshed || error != IED_ERROR_OK) {
                if (refreshed) ClientReportControlBlock_destroy(refreshed);
                ClientReportControlBlock_destroy(rcb);
                IedConnection_close(connection);
                IedConnection_destroy(connection);
                return 7;
            }
            ClientReportControlBlock_destroy(refreshed);
            if (enable_gi) {
                int triggers = ClientReportControlBlock_getTrgOps(rcb);
                if (triggers & TRG_OPT_GI) {
                    ClientReportControlBlock_destroy(rcb);
                    IedConnection_close(connection);
                    IedConnection_destroy(connection);
                    return 12;
                }
                ClientReportControlBlock_setTrgOps(rcb, triggers | TRG_OPT_GI);
                puts("stage=rcb_trigger_write");
                fflush(stdout);
                IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_TRG_OPS, true);
                if (error != IED_ERROR_OK) {
                    ClientReportControlBlock_destroy(rcb);
                    IedConnection_close(connection);
                    IedConnection_destroy(connection);
                    return 13;
                }
                puts("stage=rcb_trigger_read");
                fflush(stdout);
                refreshed = IedConnection_getRCBValues(connection, &error, reference, NULL);
                if (!refreshed || error != IED_ERROR_OK ||
                    !(ClientReportControlBlock_getTrgOps(refreshed) & TRG_OPT_GI)) {
                    if (refreshed) ClientReportControlBlock_destroy(refreshed);
                    ClientReportControlBlock_destroy(rcb);
                    IedConnection_close(connection);
                    IedConnection_destroy(connection);
                    return 14;
                }
                ClientReportControlBlock_destroy(refreshed);
            }
            if (!unbuffered) {
                MmsValue* entry_id = ClientReportControlBlock_getEntryId(rcb);
                if (!entry_id || MmsValue_getOctetStringSize(entry_id) != 8) {
                    ClientReportControlBlock_destroy(rcb);
                    IedConnection_close(connection);
                    IedConnection_destroy(connection);
                    return 8;
                }
                bool nonzero = false;
                uint8_t* entry_bytes = MmsValue_getOctetStringBuffer(entry_id);
                for (int index = 0; index < 8; index++) nonzero |= entry_bytes[index] != 0;
                if (nonzero) {
                    puts("stage=rcb_anchor_write");
                    fflush(stdout);
                    IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_ENTRY_ID, true);
                    if (error != IED_ERROR_OK) {
                        ClientReportControlBlock_destroy(rcb);
                        IedConnection_close(connection);
                        IedConnection_destroy(connection);
                        return 9;
                    }
                }
                puts("stage=rcb_anchor_read");
                fflush(stdout);
                refreshed = IedConnection_getRCBValues(connection, &error, reference, NULL);
                if (!refreshed || error != IED_ERROR_OK) {
                    if (refreshed) ClientReportControlBlock_destroy(refreshed);
                    ClientReportControlBlock_destroy(rcb);
                    IedConnection_close(connection);
                    IedConnection_destroy(connection);
                    return 10;
                }
                ClientReportControlBlock_destroy(refreshed);
            }
        }
        if (lifecycle) {
            puts("stage=rcb_enable_write");
            fflush(stdout);
        }
        ClientReportControlBlock_setRptEna(rcb, true);
        IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_RPT_ENA, true);
        fprintf(stderr, "enable_rcb_error=%d\n", error);
        if (lifecycle && error == IED_ERROR_OK) {
            puts("stage=rcb_enabled_read");
            fflush(stdout);
            ClientReportControlBlock refreshed = IedConnection_getRCBValues(
                connection, &error, reference, NULL);
            if (!refreshed || error != IED_ERROR_OK) {
                if (refreshed) ClientReportControlBlock_destroy(refreshed);
                ClientReportControlBlock_destroy(rcb);
                IedConnection_close(connection);
                IedConnection_destroy(connection);
                return 11;
            }
            ClientReportControlBlock_destroy(refreshed);
        }
        if (error == IED_ERROR_OK) {
            IedConnection_triggerGIReport(connection, &error, reference);
            fprintf(stderr, "gi_error=%d\n", error);
            Thread_sleep(200);
        }
        ClientReportControlBlock_setRptEna(rcb, false);
        IedConnection_setRCBValues(connection, &error, rcb, RCB_ELEMENT_RPT_ENA, true);
        ClientReportControlBlock_destroy(rcb);
        IedConnection_close(connection);
        IedConnection_destroy(connection);
        return reports > 0 ? 0 : 6;
    }
    return 2;
}
