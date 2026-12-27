/* Independent lib60870-only peer. No product code or physical outputs are linked. */
#include "cs104_slave.h"
#include "hal_thread.h"
#include "hal_time.h"
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile sig_atomic_t running = 1;
static volatile sig_atomic_t release_general = 0;
static volatile sig_atomic_t spontaneous = 0;
static bool commissioning_mode;
static bool supplement_mode;
static bool failed;
static bool silent_mode;
static bool sbo_mode;
static IMasterConnection selection_connection;
static int base_address;
static CS104_Slave server;
static IMasterConnection active_connection;
static CS101_ASDU pending_general;
static unsigned associations;
static unsigned observations;

static void stop(int signal_number) { (void)signal_number; running = 0; }
static void release(int signal_number) { (void)signal_number; release_general = 1; }
static void announce(int signal_number) { (void)signal_number; spontaneous = 1; }

/* The station table deliberately excludes a valid spontaneous-only object. */
static void emit_point(int offset, CS101_CauseOfTransmission cause)
{
    int ioa = base_address + offset;
    InformationObject object = (InformationObject)SinglePointInformation_create(
        NULL, ioa, true, IEC60870_QUALITY_GOOD);
    CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server),
        false, cause, 0, 0x1234, false, false);
    if (object == NULL || asdu == NULL || active_connection == NULL
        || !CS101_ASDU_addInformationObject(asdu, object)
        || !IMasterConnection_sendASDU(active_connection, asdu)) failed = true;
    if (object != NULL) InformationObject_destroy(object);
    if (asdu != NULL) CS101_ASDU_destroy(asdu);
    if (!failed) {
        printf("STATION:4660:%d:%d\n", ioa, (int)cause);
        fflush(stdout);
    }
}

static bool valid_request(CS101_ASDU asdu)
{
    return CS101_ASDU_getCA(asdu) == 0x1234 && CS101_ASDU_getOA(asdu) == 0
        && !CS101_ASDU_isTest(asdu) && !CS101_ASDU_isNegative(asdu)
        && CS101_ASDU_getCOT(asdu) == CS101_COT_ACTIVATION
        && CS101_ASDU_getNumberOfElements(asdu) == 1;
}

static void connection_event(void* parameter, IMasterConnection connection, CS104_PeerConnectionEvent event)
{
    (void)parameter;
    if (event == CS104_CON_EVENT_ACTIVATED) {
        if (active_connection != NULL && active_connection != connection) { failed = true; return; }
        active_connection = connection;
        ++associations;
        printf("ASSOCIATION:%u\n", associations);
        fflush(stdout);
    }
    if (event == CS104_CON_EVENT_CONNECTION_CLOSED && active_connection == connection) {
        active_connection = NULL;
        if (selection_connection == connection) selection_connection = NULL;
        if (pending_general != NULL) { CS101_ASDU_destroy(pending_general); pending_general = NULL; }
    }
}

static bool general(void* parameter, IMasterConnection connection, CS101_ASDU asdu, uint8_t qoi)
{
    (void)parameter;
    bool valid = valid_request(asdu) && qoi >= 20 && qoi <= 36 && pending_general == NULL
        && (!commissioning_mode || qoi == 20);
    printf("GI_REQUEST:%u:%s\n", qoi, valid ? "OK" : "INVALID");
    fflush(stdout);
    if (!valid) { failed = true; IMasterConnection_sendACT_CON(connection, asdu, true); return true; }
    if (!IMasterConnection_sendACT_CON(connection, asdu, false)) { failed = true; return true; }
    pending_general = CS101_ASDU_clone(asdu, NULL);
    if (pending_general == NULL) failed = true;
    puts("GI_HELD");
    fflush(stdout);
    return true;
}

static bool counter(void* parameter, IMasterConnection connection, CS101_ASDU asdu, QualifierOfCIC qcc)
{
    (void)parameter;
    bool valid = valid_request(asdu) && qcc >= 1 && qcc <= 5;
    printf("CI_REQUEST:%u:%s\n", (unsigned)qcc, valid ? "READ_ONLY" : "INVALID");
    fflush(stdout);
    if (!valid || !IMasterConnection_sendACT_CON(connection, asdu, true)) failed = true;
    return true;
}

/* The independent library decodes SE/value/COT; no product codec supplies its oracle. */
static bool control(void* parameter, IMasterConnection connection, CS101_ASDU asdu)
{
    (void)parameter;
    if (CS101_ASDU_getTypeID(asdu) != C_SE_NA_1) return false;
    InformationObject object = CS101_ASDU_getElement(asdu, 0);
    bool select = object != NULL && SetpointCommandNormalized_isSelect((SetpointCommandNormalized)object);
    CS101_CauseOfTransmission cause = CS101_ASDU_getCOT(asdu);
    bool facts = object != NULL && CS101_ASDU_getCA(asdu) == 0x1234
        && CS101_ASDU_getOA(asdu) == 0 && !CS101_ASDU_isTest(asdu) && !CS101_ASDU_isNegative(asdu)
        && CS101_ASDU_getNumberOfElements(asdu) == 1
        && InformationObject_getObjectAddress(object) == base_address
        && SetpointCommandNormalized_getValue((SetpointCommandNormalized)object) == 0.5f
        && SetpointCommandNormalized_getQL((SetpointCommandNormalized)object) == 0;
    if (object != NULL) InformationObject_destroy(object);
    if (!sbo_mode) {
        bool valid = facts && cause == CS101_COT_ACTIVATION && !select;
        printf("CONTROL:48:%s\n", valid ? "OK" : "INVALID");
        fflush(stdout);
        if (!valid || !IMasterConnection_sendACT_CON(connection, asdu, !valid)
            || (valid && !IMasterConnection_sendACT_TERM(connection, asdu))) failed = true;
        return true;
    }
    bool cancel = cause == CS101_COT_DEACTIVATION;
    bool valid = facts && ((cause == CS101_COT_ACTIVATION
        && (select ? selection_connection == NULL : selection_connection == connection))
        || (cancel && select && selection_connection == connection));
    printf("SBO:%s:%s\n", cancel ? "CANCEL" : (select ? "SELECT" : "EXECUTE"), valid ? "OK" : "INVALID");
    fflush(stdout);
    if (!valid) { failed = true; return true; }
    if (cancel) {
        CS101_ASDU_setCOT(asdu, CS101_COT_DEACTIVATION_CON);
        CS101_ASDU_setNegative(asdu, false);
        if (!IMasterConnection_sendASDU(connection, asdu)) failed = true;
        else selection_connection = NULL;
    }
    else if (select) {
        if (!IMasterConnection_sendACT_CON(connection, asdu, false)) failed = true;
        else selection_connection = connection;
    }
    else {
        if (!IMasterConnection_sendACT_CON(connection, asdu, false)
            || !IMasterConnection_sendACT_TERM(connection, asdu)) failed = true;
        else selection_connection = NULL;
    }
    return true;
}

static void observation(void)
{
    if (active_connection == NULL) return;
    InformationObject object;
    CS101_CauseOfTransmission cause;
    if (silent_mode) {
        object = (InformationObject)EndOfInitialization_create(NULL, 0);
        cause = CS101_COT_INITIALIZED;
    }
    else {
        object = (InformationObject)SinglePointInformation_create(NULL,
            commissioning_mode ? base_address : base_address + 16,
            (observations & 1u) != 0, IEC60870_QUALITY_GOOD);
        cause = CS101_COT_SPONTANEOUS;
    }
    CS101_ASDU asdu = CS101_ASDU_create(CS104_Slave_getAppLayerParameters(server), false,
        cause, 0, 0x1234, false, false);
    if (object == NULL || asdu == NULL) failed = true;
    else if (!CS101_ASDU_addInformationObject(asdu, object)
        || !IMasterConnection_sendASDU(active_connection, asdu)) failed = true;
    if (object != NULL) InformationObject_destroy(object);
    if (asdu != NULL) CS101_ASDU_destroy(asdu);
    if (!failed) {
        ++observations;
        printf("SOURCE:%u:%s\n", observations, silent_mode ? "SYSTEM_ONLY" : "PROCESS");
        fflush(stdout);
    }
}

int main(int argc, char** argv)
{
    if (argc != 3 && argc != 4) return 2;
    char* end = NULL;
    errno = 0;
    long port = strtol(argv[1], &end, 10);
    if (errno || end == argv[1] || *end || port < 1 || port > 65535) return 2;
    errno = 0;
    long address = strtol(argv[2], &end, 10);
    if (errno || end == argv[2] || *end || address < 1 || address > 16777199) return 2;
    base_address = (int)address;
    if (argc == 4) {
        if (strcmp(argv[3], "silent") == 0) silent_mode = true;
        else if (strcmp(argv[3], "commissioning") == 0) commissioning_mode = true;
        else if (strcmp(argv[3], "supplement") == 0) {
            commissioning_mode = true;
            supplement_mode = true;
        }
        else if (strcmp(argv[3], "sbo") == 0) sbo_mode = true;
        else return 2;
    }
    signal(SIGTERM, stop);
    signal(SIGINT, stop);
    signal(SIGUSR1, release);
    if (commissioning_mode) signal(SIGUSR2, announce);
    server = CS104_Slave_create(64, 64);
    if (server == NULL) return 3;
    CS104_Slave_setLocalAddress(server, "127.0.0.1");
    CS104_Slave_setLocalPort(server, (int)port);
    CS104_Slave_setMaxOpenConnections(server, 1);
    CS104_Slave_setConnectionEventHandler(server, connection_event, NULL);
    CS104_Slave_setInterrogationHandler(server, general, NULL);
    CS104_Slave_setCounterInterrogationHandler(server, counter, NULL);
    CS104_Slave_setASDUHandler(server, control, NULL);
    /* One public threadless owner avoids connection-pointer lifetime races. */
    CS104_Slave_startThreadless(server);
    if (!CS104_Slave_isRunning(server)) { CS104_Slave_destroy(server); return 4; }
    puts("ready");
    fflush(stdout);
    uint64_t next_observation = 0;
    unsigned announcement = 0;
    while (running && !failed) {
        CS104_Slave_tick(server);
        if (commissioning_mode && spontaneous && active_connection != NULL) {
            spontaneous = 0;
            int offset = supplement_mode ? (announcement == 0 ? 1 : 10) : 10 + (int)(announcement % 10);
            ++announcement;
            emit_point(offset, CS101_COT_SPONTANEOUS);
        }
        if (pending_general != NULL && active_connection != NULL && release_general) {
            if (commissioning_mode) {
                release_general = 0;
                emit_point(0, CS101_COT_INTERROGATED_BY_STATION);
                emit_point(1, CS101_COT_INTERROGATED_BY_STATION);
            }
            if (!IMasterConnection_sendACT_TERM(active_connection, pending_general)) failed = true;
            CS101_ASDU_destroy(pending_general);
            pending_general = NULL;
            puts("GI_COMPLETED");
            fflush(stdout);
        }
        uint64_t now = Hal_getTimeInMs();
        if (now >= next_observation) {
            observation();
            next_observation = now + 100;
        }
        Thread_sleep(5);
    }
    if (pending_general != NULL) { CS101_ASDU_destroy(pending_general); pending_general = NULL; }
    CS104_Slave_stopThreadless(server);
    active_connection = NULL;
    CS104_Slave_destroy(server);
    return failed ? 5 : 0;
}
