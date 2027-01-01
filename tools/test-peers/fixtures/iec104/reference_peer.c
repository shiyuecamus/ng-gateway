/* Independent public lib60870 fixture; this file is never linked into the product. */
#include "cs104_slave.h"
#include "hal_thread.h"
#include <errno.h>
#include <signal.h>
#include <poll.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile sig_atomic_t running = 1;
static _Atomic int failed = 0;
static int point_address;
static bool monitoring_mode;
static bool command_mode;
static bool operator_mode;
static bool confirmation_mode;
static bool late_mode;
static bool extension_mode;
static bool resolved_time_mode;
static bool delta_mode;

static void publish_bits(CS104_Slave server, int first, int count, bool value)
{
    CS101_ASDU data = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
        false, CS101_COT_SPONTANEOUS, 0, 1, false, false);
    if (data == NULL) { atomic_store(&failed, 1); return; }
    for (int i = 0; i < count; ++i) {
        InformationObject point = (InformationObject)SinglePointInformation_create(
            NULL, point_address + first + i, value, IEC60870_QUALITY_GOOD);
        if (point == NULL || !CS101_ASDU_addInformationObject(data, point)) atomic_store(&failed, 1);
        if (point != NULL) InformationObject_destroy(point);
    }
    if (!atomic_load(&failed)) CS104_Slave_enqueueASDU(server, data);
    CS101_ASDU_destroy(data);
}


/* Process/system vectors come from public independent constructors in a separate test process. */
static void enqueue_commands(CS104_Slave server, const CP56Time2a time)
{
    struct sCP16Time2a elapsed = {{0}};
    CP16Time2a_setEplapsedTimeInMs(&elapsed, 1234);
    for (int type = 45; type <= 107; ++type) {
        InformationObject object = NULL;
        switch (type) {
        case 45: object = (InformationObject)SingleCommand_create(NULL, point_address, true, true, 1); break;
        case 46: object = (InformationObject)DoubleCommand_create(NULL, point_address, 2, true, 3); break;
        case 47: object = (InformationObject)StepCommand_create(NULL, point_address, IEC60870_STEP_LOWER, true, 2); break;
        case 48: object = (InformationObject)SetpointCommandNormalized_create(NULL, point_address, -0.5f, true, 0); break;
        case 49: object = (InformationObject)SetpointCommandScaled_create(NULL, point_address, -12345, true, 0); break;
        case 50: object = (InformationObject)SetpointCommandShort_create(NULL, point_address, -2.5f, true, 0); break;
        case 51: object = (InformationObject)Bitstring32Command_create(NULL, point_address, 0x89abcdef); break;
        case 58: object = (InformationObject)SingleCommandWithCP56Time2a_create(NULL, point_address, true, true, 1, time); break;
        case 59: object = (InformationObject)DoubleCommandWithCP56Time2a_create(NULL, point_address, 2, true, 3, time); break;
        case 60: object = (InformationObject)StepCommandWithCP56Time2a_create(NULL, point_address, IEC60870_STEP_LOWER, true, 2, time); break;
        case 61: object = (InformationObject)SetpointCommandNormalizedWithCP56Time2a_create(NULL, point_address, -0.5f, true, 0, time); break;
        case 62: object = (InformationObject)SetpointCommandScaledWithCP56Time2a_create(NULL, point_address, -12345, true, 0, time); break;
        case 63: object = (InformationObject)SetpointCommandShortWithCP56Time2a_create(NULL, point_address, -2.5f, true, 0, time); break;
        case 64: object = (InformationObject)Bitstring32CommandWithCP56Time2a_create(NULL, point_address, 0x89abcdef, time); break;
        case 70: object = (InformationObject)EndOfInitialization_create(NULL, 0x82); break;
        case 100: object = (InformationObject)InterrogationCommand_create(NULL, 0, 36); break;
        case 101: object = (InformationObject)CounterInterrogationCommand_create(NULL, 0, 0xc5); break;
        case 102: object = (InformationObject)ReadCommand_create(NULL, point_address); break;
        case 103: object = (InformationObject)ClockSynchronizationCommand_create(NULL, 0, time); break;
        case 104: object = (InformationObject)TestCommand_create(NULL); break;
        case 105: object = (InformationObject)ResetProcessCommand_create(NULL, 0, 2); break;
        case 106: object = (InformationObject)DelayAcquisitionCommand_create(NULL, 0, &elapsed); break;
        case 107: object = (InformationObject)TestCommandWithCP56Time2a_create(NULL, 0x1234, time); break;
        default: continue;
        }
        CS101_CauseOfTransmission cause = type == 70 ? CS101_COT_INITIALIZED
            : (type == 102 ? CS101_COT_REQUEST : CS101_COT_ACTIVATION_CON);
        CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
                                          false, cause, 9, 0x1234, true, false);
        if (asdu == NULL || object == NULL) {
            if (asdu != NULL) CS101_ASDU_destroy(asdu);
            if (object != NULL) InformationObject_destroy(object);
            atomic_store(&failed, 1);
            return;
        }
        if (!CS101_ASDU_addInformationObject(asdu, object))
            atomic_store(&failed, 1);
        else
            CS104_Slave_enqueueASDU(server, asdu);
        InformationObject_destroy(object);
        CS101_ASDU_destroy(asdu);
    }
}

/* Test controls have no attached physical outputs; received facts are checked by the independent decoder. */
static bool command_received(void* parameter, IMasterConnection connection, CS101_ASDU asdu)
{
    (void)parameter;
    TypeID type = CS101_ASDU_getTypeID(asdu);
    InformationObject object = CS101_ASDU_getElement(asdu, 0);
    bool valid = object != NULL && CS101_ASDU_getNumberOfElements(asdu) == 1
        && CS101_ASDU_getCA(asdu) == 0x1234 && CS101_ASDU_getOA(asdu) == (operator_mode ? 0 : 9)
        && CS101_ASDU_getCOT(asdu) == CS101_COT_ACTIVATION
        && CS101_ASDU_isTest(asdu) == !operator_mode && !CS101_ASDU_isNegative(asdu);
    int address = object == NULL ? -1 : InformationObject_getObjectAddress(object);
    if (valid && operator_mode) {
        switch (type) {
        case C_SE_NA_1:
            valid = address == point_address && SetpointCommandNormalized_getValue((SetpointCommandNormalized)object) == 0.5f
                && !SetpointCommandNormalized_isSelect((SetpointCommandNormalized)object); break;
        case C_BO_NA_1:
            valid = address == point_address + 1 && Bitstring32Command_getValue((Bitstring32Command)object) == UINT32_MAX; break;
        case C_DC_NA_1:
            valid = address == point_address + 2 && DoubleCommand_getState((DoubleCommand)object) == 2
                && !DoubleCommand_isSelect((DoubleCommand)object) && DoubleCommand_getQU((DoubleCommand)object) == 0; break;
        default: valid = false; break;
        }
    }
    else if (valid) {
        switch (type) {
        case C_SC_NA_1: case C_SC_TA_1:
            valid = address == point_address && SingleCommand_getState((SingleCommand)object)
                && !SingleCommand_isSelect((SingleCommand)object) && SingleCommand_getQU((SingleCommand)object) == 1; break;
        case C_DC_NA_1: case C_DC_TA_1:
            valid = address == point_address && DoubleCommand_getState((DoubleCommand)object) == 2
                && !DoubleCommand_isSelect((DoubleCommand)object) && DoubleCommand_getQU((DoubleCommand)object) == 3; break;
        case C_RC_NA_1: case C_RC_TA_1:
            valid = address == point_address && StepCommand_getState((StepCommand)object) == IEC60870_STEP_LOWER
                && !StepCommand_isSelect((StepCommand)object) && StepCommand_getQU((StepCommand)object) == 2; break;
        case C_SE_NA_1: case C_SE_TA_1:
            valid = address == point_address && SetpointCommandNormalized_getValue((SetpointCommandNormalized)object) == -0.5f
                && !SetpointCommandNormalized_isSelect((SetpointCommandNormalized)object) && SetpointCommandNormalized_getQL((SetpointCommandNormalized)object) == 0; break;
        case C_SE_NB_1: case C_SE_TB_1:
            valid = address == point_address && SetpointCommandScaled_getValue((SetpointCommandScaled)object) == -12345
                && !SetpointCommandScaled_isSelect((SetpointCommandScaled)object) && SetpointCommandScaled_getQL((SetpointCommandScaled)object) == 0; break;
        case C_SE_NC_1: case C_SE_TC_1:
            valid = address == point_address && SetpointCommandShort_getValue((SetpointCommandShort)object) == -2.5f
                && !SetpointCommandShort_isSelect((SetpointCommandShort)object) && SetpointCommandShort_getQL((SetpointCommandShort)object) == 0; break;
        case C_BO_NA_1: case C_BO_TA_1:
            valid = address == point_address && Bitstring32Command_getValue((Bitstring32Command)object) == 0x89abcdef; break;
        case C_IC_NA_1:
            valid = address == 0 && InterrogationCommand_getQOI((InterrogationCommand)object) == 36; break;
        case C_CI_NA_1:
            valid = address == 0 && CounterInterrogationCommand_getQCC((CounterInterrogationCommand)object) == 5; break;
        default: valid = false; break;
        }
    }
    if (object != NULL) InformationObject_destroy(object);
    printf("REQUEST:%u:%d:%s\n", (unsigned)type, address, valid ? "OK" : "INVALID");
    fflush(stdout);
    if (!valid) atomic_store(&failed, 1);
    const bool rejected = confirmation_mode && type == C_BO_NA_1;
    const bool acceptance_only = confirmation_mode && type == C_DC_NA_1;
    if (!IMasterConnection_sendACT_CON(connection, asdu, !valid || rejected)) atomic_store(&failed, 1);
    /* Deliberate peer latency tests post-deadline evidence on the original TCP association. */
    if (valid && late_mode && type == C_DC_NA_1) Thread_sleep(2000);
    if (valid && !rejected && !acceptance_only && !IMasterConnection_sendACT_TERM(connection, asdu)) atomic_store(&failed, 1);
    return true;
}

/* Public independent constructors supply all monitoring wire formats, never product encoders. */
static void enqueue_monitoring(CS104_Slave server, const CP56Time2a full)
{
    struct sCP24Time2a partial = {{0}};
    CP24Time2a_setMillisecond(&partial, 234);
    CP24Time2a_setSecond(&partial, 1);
    CP24Time2a_setMinute(&partial, 18);
    CP24Time2a_setInvalid(&partial, true);
    CP24Time2a_setSubstituted(&partial, true);
    struct sCP16Time2a elapsed = {{0}};
    CP16Time2a_setEplapsedTimeInMs(&elapsed, 1234);
    struct sBinaryCounterReading counter = {{0}};
    BinaryCounterReading_create(&counter, INT32_MIN, 3, true, true, true);
    struct sStatusAndStatusChangeDetection scd = {{0x5a, 0xa5, 0xa5, 0x5a}};
    QualityDescriptor quality = IEC60870_QUALITY_INVALID | IEC60870_QUALITY_NON_TOPICAL
        | IEC60870_QUALITY_SUBSTITUTED | IEC60870_QUALITY_BLOCKED | IEC60870_QUALITY_OVERFLOW;
    QualityDescriptorP qdp = IEC60870_QUALITY_SUBSTITUTED | IEC60870_QUALITY_BLOCKED
        | IEC60870_QUALITY_ELAPSED_TIME_INVALID;
    StartEvent start = IEC60870_START_EVENT_GS | IEC60870_START_EVENT_SL2 | IEC60870_START_EVENT_SRD;
    OutputCircuitInfo output = IEC60870_OUTPUT_CI_GC | IEC60870_OUTPUT_CI_CL3;
    tSingleEvent event = 0;
    SingleEvent_setEventState(&event, IEC60870_EVENTSTATE_ON);
    SingleEvent_setQDP(&event, qdp);
    for (int type = 1; type <= 40; ++type) {
        InformationObject point = NULL;
        switch (type) {
        case 1: point = (InformationObject)SinglePointInformation_create(NULL, point_address, true, quality); break;
        case 2: point = (InformationObject)SinglePointWithCP24Time2a_create(NULL, point_address, true, quality, &partial); break;
        case 3: point = (InformationObject)DoublePointInformation_create(NULL, point_address, IEC60870_DOUBLE_POINT_ON, quality); break;
        case 4: point = (InformationObject)DoublePointWithCP24Time2a_create(NULL, point_address, IEC60870_DOUBLE_POINT_ON, quality, &partial); break;
        case 5: point = (InformationObject)StepPositionInformation_create(NULL, point_address, -1, true, quality); break;
        case 6: point = (InformationObject)StepPositionWithCP24Time2a_create(NULL, point_address, -1, true, quality, &partial); break;
        case 7: point = (InformationObject)BitString32_createEx(NULL, point_address, 0x89abcdef, quality); break;
        case 8: point = (InformationObject)Bitstring32WithCP24Time2a_createEx(NULL, point_address, 0x89abcdef, quality, &partial); break;
        case 9: point = (InformationObject)MeasuredValueNormalized_create(NULL, point_address, -1.0f, quality); break;
        case 10: point = (InformationObject)MeasuredValueNormalizedWithCP24Time2a_create(NULL, point_address, -1.0f, quality, &partial); break;
        case 11: point = (InformationObject)MeasuredValueScaled_create(NULL, point_address, -12345, quality); break;
        case 12: point = (InformationObject)MeasuredValueScaledWithCP24Time2a_create(NULL, point_address, -12345, quality, &partial); break;
        case 13: point = (InformationObject)MeasuredValueShort_create(NULL, point_address, -2.5f, quality); break;
        case 14: point = (InformationObject)MeasuredValueShortWithCP24Time2a_create(NULL, point_address, -2.5f, quality, &partial); break;
        case 15: point = (InformationObject)IntegratedTotals_create(NULL, point_address, &counter); break;
        case 16: point = (InformationObject)IntegratedTotalsWithCP24Time2a_create(NULL, point_address, &counter, &partial); break;
        case 17: point = (InformationObject)EventOfProtectionEquipment_create(NULL, point_address, &event, &elapsed, &partial); break;
        case 18: point = (InformationObject)PackedStartEventsOfProtectionEquipment_create(NULL, point_address, start, qdp, &elapsed, &partial); break;
        case 19: point = (InformationObject)PackedOutputCircuitInfo_create(NULL, point_address, output, qdp, &elapsed, &partial); break;
        case 20: point = (InformationObject)PackedSinglePointWithSCD_create(NULL, point_address, &scd, quality); break;
        case 21: point = (InformationObject)MeasuredValueNormalizedWithoutQuality_create(NULL, point_address, -1.0f); break;
        case 30: point = (InformationObject)SinglePointWithCP56Time2a_create(NULL, point_address, true, quality, full); break;
        case 31: point = (InformationObject)DoublePointWithCP56Time2a_create(NULL, point_address, IEC60870_DOUBLE_POINT_ON, quality, full); break;
        case 32: point = (InformationObject)StepPositionWithCP56Time2a_create(NULL, point_address, -1, true, quality, full); break;
        case 33: point = (InformationObject)Bitstring32WithCP56Time2a_createEx(NULL, point_address, 0x89abcdef, quality, full); break;
        case 34: point = (InformationObject)MeasuredValueNormalizedWithCP56Time2a_create(NULL, point_address, -1.0f, quality, full); break;
        case 35: point = (InformationObject)MeasuredValueScaledWithCP56Time2a_create(NULL, point_address, -12345, quality, full); break;
        case 36: point = (InformationObject)MeasuredValueShortWithCP56Time2a_create(NULL, point_address, -2.5f, quality, full); break;
        case 37: point = (InformationObject)IntegratedTotalsWithCP56Time2a_create(NULL, point_address, &counter, full); break;
        case 38: point = (InformationObject)EventOfProtectionEquipmentWithCP56Time2a_create(NULL, point_address, &event, &elapsed, full); break;
        case 39: point = (InformationObject)PackedStartEventsOfProtectionEquipmentWithCP56Time2a_create(NULL, point_address, start, qdp, &elapsed, full); break;
        case 40: point = (InformationObject)PackedOutputCircuitInfoWithCP56Time2a_create(NULL, point_address, output, qdp, &elapsed, full); break;
        default: continue;
        }
        CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
                                          false, CS101_COT_SPONTANEOUS, 9, 0x1234, true, false);
        if (asdu == NULL || point == NULL) {
            if (asdu != NULL) CS101_ASDU_destroy(asdu);
            if (point != NULL) InformationObject_destroy(point);
            atomic_store(&failed, 1);
            return;
        }
        if (!CS101_ASDU_addInformationObject(asdu, point))
            atomic_store(&failed, 1);
        else
            CS104_Slave_enqueueASDU(server, asdu);
        InformationObject_destroy(point);
        CS101_ASDU_destroy(asdu);
    }
}

static void enqueue_extensions(CS104_Slave server, const CP56Time2a timestamp)
{
    const int types[] = {41, 110, 111, 112, 113, 120, 121, 122, 123, 124, 125, 126, 127};
    struct sBinaryCounterReading counter = {{0}};
    BinaryCounterReading_create(&counter, -12345, 31, true, true, true);
    uint8_t data[] = {0, 0x68, 0xff, 1, 0};
    struct sCP56Time2a other = {{0xff, 0xff, 63, 31, 0, 0, 255}};
    for (size_t index = 0; index < sizeof(types) / sizeof(types[0]); ++index) {
        InformationObject object = NULL;
        switch (types[index]) {
        case 41: object = (InformationObject)IntegratedTotalsForSecurityStatistics_create(NULL, point_address, 0xbeef, &counter, timestamp); break;
        case 110: object = (InformationObject)ParameterNormalizedValue_create(NULL, point_address, -0.5f, 0xc3); break;
        case 111: object = (InformationObject)ParameterScaledValue_create(NULL, point_address, -12345, 0x84); break;
        case 112: object = (InformationObject)ParameterFloatValue_create(NULL, point_address, -2.5f, 0x43); break;
        case 113: object = (InformationObject)ParameterActivation_create(NULL, point_address, 3); break;
        case 120:
            object = (InformationObject)FileReady_create(NULL, point_address, 0xabcd, 0x123456, false);
            if (object != NULL)
                FileReady_setFRQ((FileReady)object, 0x83);
            break;
        case 121:
            object = (InformationObject)SectionReady_create(NULL, point_address, 0xabcd, 0xef, 0x123456, true);
            if (object != NULL)
                SectionReady_setSRQ((SectionReady)object, 0x84);
            break;
        case 122: object = (InformationObject)FileCallOrSelect_create(NULL, point_address, 0xabcd, 0xef, 7); break;
        case 123: object = (InformationObject)FileLastSegmentOrSection_create(NULL, point_address, 0xabcd, 0xef, 4, 0xa7); break;
        case 124: object = (InformationObject)FileACK_create(NULL, point_address, 0xabcd, 0xef, 0x42); break;
        case 125: object = (InformationObject)FileSegment_create(NULL, point_address, 0xabcd, 0xef, data, sizeof(data)); break;
        case 126: object = (InformationObject)FileDirectory_create(NULL, point_address, 0xabcd, 0x123456, 0xe3, timestamp); break;
        case 127: object = (InformationObject)QueryLog_create(NULL, point_address, 0xabcd, timestamp, &other); break;
        default: atomic_store(&failed, 1); return;
        }
        CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server), false,
                                           CS101_COT_FILE_TRANSFER, 9, 0x1234, true, true);
        if (asdu == NULL || object == NULL) {
            if (asdu != NULL) CS101_ASDU_destroy(asdu);
            if (object != NULL) InformationObject_destroy(object);
            atomic_store(&failed, 1); return;
        }
        if (!CS101_ASDU_addInformationObject(asdu, object)) atomic_store(&failed, 1);
        else CS104_Slave_enqueueASDU(server, asdu);
        InformationObject_destroy(object); CS101_ASDU_destroy(asdu);
    }
}

static void stop(int signal_number)
{
    (void) signal_number;
    running = 0;
}

static void connection_event(void* parameter, IMasterConnection connection,
                             CS104_PeerConnectionEvent event)
{
    (void) connection;
    if (event != CS104_CON_EVENT_ACTIVATED)
        return;
    CS104_Slave server = parameter;
    if (delta_mode) { publish_bits(server, 0, 8, false); return; }
    CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
                                      false, CS101_COT_SPONTANEOUS, 0, 1, false, false);
    InformationObject point = (InformationObject)
        SinglePointInformation_create(NULL, point_address, true, IEC60870_QUALITY_GOOD);
    if (asdu == NULL || point == NULL) {
        if (asdu != NULL) CS101_ASDU_destroy(asdu);
        if (point != NULL) InformationObject_destroy(point);
        atomic_store(&failed, 1);
        return;
    }
    if (!CS101_ASDU_addInformationObject(asdu, point))
        atomic_store(&failed, 1);
    else
        CS104_Slave_enqueueASDU(server, asdu);
    InformationObject_destroy(point);
    CS101_ASDU_destroy(asdu);

    const int positions[] = {-64, -1, 0, 63};
    for (size_t index = 0; index < sizeof(positions) / sizeof(positions[0]); ++index) {
        for (int transient = 0; transient < 2; ++transient) {
            QualityDescriptor quality = positions[index] == -1 && transient
                ? IEC60870_QUALITY_INVALID : IEC60870_QUALITY_GOOD;
            asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
                                    false, CS101_COT_SPONTANEOUS, 0, 1, false, false);
            point = (InformationObject)StepPositionInformation_create(
                NULL, point_address, positions[index], transient != 0, quality);
            if (asdu == NULL || point == NULL) {
                if (asdu != NULL) CS101_ASDU_destroy(asdu);
                if (point != NULL) InformationObject_destroy(point);
                atomic_store(&failed, 1);
                return;
            }
            if (!CS101_ASDU_addInformationObject(asdu, point))
                atomic_store(&failed, 1);
            else
                CS104_Slave_enqueueASDU(server, asdu);
            InformationObject_destroy(point);
            CS101_ASDU_destroy(asdu);
        }
    }
    struct sCP56Time2a timestamp = {{0}};
    CP56Time2a_setMillisecond(&timestamp, 234);
    CP56Time2a_setSecond(&timestamp, 1);
    CP56Time2a_setMinute(&timestamp, 18);
    CP56Time2a_setHour(&timestamp, 3);
    CP56Time2a_setDayOfMonth(&timestamp, 5);
    CP56Time2a_setDayOfWeek(&timestamp, 5);
    CP56Time2a_setMonth(&timestamp, 6);
    CP56Time2a_setYear(&timestamp, 26);
    CP56Time2a_setInvalid(&timestamp, true);
    CP56Time2a_setSubstituted(&timestamp, true);
    CP56Time2a_setSummerTime(&timestamp, true);
    if (resolved_time_mode) {
        CP56Time2a_setInvalid(&timestamp, false);
        CP56Time2a_setSubstituted(&timestamp, false);
        CP56Time2a_setSummerTime(&timestamp, false);
    }
    asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
                            false, CS101_COT_SPONTANEOUS, 0, 1, true, false);
    point = (InformationObject)SinglePointWithCP56Time2a_create(NULL, point_address,
                            true, IEC60870_QUALITY_GOOD, &timestamp);
    if (asdu == NULL || point == NULL) {
        if (asdu != NULL) CS101_ASDU_destroy(asdu);
        if (point != NULL) InformationObject_destroy(point);
        atomic_store(&failed, 1);
        return;
    }
    if (!CS101_ASDU_addInformationObject(asdu, point))
        atomic_store(&failed, 1);
    else
        CS104_Slave_enqueueASDU(server, asdu);
    InformationObject_destroy(point);
    CS101_ASDU_destroy(asdu);
    if (monitoring_mode)
        enqueue_monitoring(server, &timestamp);
    if (extension_mode)
        enqueue_extensions(server, &timestamp);
    if (command_mode) {
        CP56Time2a_setInvalid(&timestamp, false);
        CP56Time2a_setSubstituted(&timestamp, false);
        CP56Time2a_setSummerTime(&timestamp, false);
        enqueue_commands(server, &timestamp);
    }
}

int main(int argc, char** argv)
{
    if (argc != 3 && argc != 4) return 2;
    if (argc == 4) {
        if (strcmp(argv[3], "monitoring") == 0) monitoring_mode = true;
        else if (strcmp(argv[3], "command") == 0) command_mode = true;
        else if (strcmp(argv[3], "operator") == 0) operator_mode = true;
        else if (strcmp(argv[3], "confirmation") == 0) { operator_mode = true; confirmation_mode = true; }
        else if (strcmp(argv[3], "late") == 0) { operator_mode = true; late_mode = true; }
        else if (strcmp(argv[3], "extension") == 0) extension_mode = true;
        else if (strcmp(argv[3], "delta") == 0) delta_mode = true;
        else if (strcmp(argv[3], "time") == 0) resolved_time_mode = true;
        else return 2;
    }
    char* end = NULL;
    errno = 0;
    long port = strtol(argv[1], &end, 10);
    if (errno != 0 || end == argv[1] || *end != '\0' || port < 1 || port > 65535)
        return 2;
    errno = 0;
    long ioa = strtol(argv[2], &end, 10);
    if (errno != 0 || end == argv[2] || *end != '\0' || ioa < 0 || ioa > 16777215)
        return 2;
    point_address = (int) ioa;
    signal(SIGTERM, stop);
    signal(SIGINT, stop);
    CS104_Slave server = CS104_Slave_create(monitoring_mode || command_mode || extension_mode ? 64 : 16, 16);
    if (server == NULL) return 3;
    CS104_Slave_setLocalAddress(server, "127.0.0.1");
    CS104_Slave_setLocalPort(server, (int) port);
    CS104_Slave_setConnectionEventHandler(server, connection_event, server);
    if (command_mode || operator_mode)
        CS104_Slave_setASDUHandler(server, command_received, NULL);
    CS104_Slave_start(server);
    if (!CS104_Slave_isRunning(server)) {
        CS104_Slave_destroy(server);
        return 4;
    }
    puts("ready");
    fflush(stdout);
    if (delta_mode) setvbuf(stdin, NULL, _IONBF, 0);
    while (running && !atomic_load(&failed)) {
        if (!delta_mode) { Thread_sleep(10); continue; }
        struct pollfd input = { .fd = 0, .events = POLLIN };
        int ready = poll(&input, 1, 50);
        if (ready < 0 && errno != EINTR) atomic_store(&failed, 1);
        if (ready <= 0) continue;
        int key = getchar();
        if (key == EOF) break;
        if (key < 'A' || key > 'H') { atomic_store(&failed, 1); break; }
        publish_bits(server, key - 'A', 1, true);
        printf("published %c\n", key);
        fflush(stdout);
    }
    CS104_Slave_stop(server);
    CS104_Slave_destroy(server);
    return atomic_load(&failed) ? 5 : 0;
}
