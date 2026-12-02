/* Independent libmodbus peer for the SDK and registered Modbus workloads. */
#define _POSIX_C_SOURCE 200809L

#include <arpa/inet.h>
#include <errno.h>
#include <inttypes.h>
#include <modbus.h>
#include <modbus-tcp.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

enum { REGISTER_COUNT = 4096, CLIENT_LIMIT = 8 };
static volatile sig_atomic_t retiring_signal;
static volatile sig_atomic_t hold_changes;

struct counters {
    unsigned active;
    unsigned reads;
    unsigned writes;
    unsigned changed_registers;
    unsigned generation;
};

static void retire(int notification) {
    retiring_signal = notification;
}

static void hold_input(int notification) {
    (void)notification;
    hold_changes = 1;
}

static int bind_loopback(uint16_t *port) {
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0)
        return -1;
    struct sockaddr_in address = {
        .sin_family = AF_INET,
    };
    socklen_t length = sizeof(address);
    if (inet_pton(AF_INET, "127.0.0.1", &address.sin_addr) != 1 ||
        bind(listener, (struct sockaddr *)&address, length) < 0 ||
        listen(listener, CLIENT_LIMIT) < 0 ||
        getsockname(listener, (struct sockaddr *)&address, &length) < 0) {
        int failure = errno;
        close(listener);
        errno = failure;
        return -1;
    }
    *port = ntohs(address.sin_port);
    return listener;
}

static void observe_connections(const struct counters *counts) {
    printf("{\"active\":%u,\"reads\":%u,\"writes\":%u}\n",
           counts->active, counts->reads, counts->writes);
}

static bool receive_one(modbus_t *protocol, modbus_mapping_t *bank, int client,
                        struct counters *counts) {
    uint8_t request[MODBUS_TCP_MAX_ADU_LENGTH];
    modbus_set_socket(protocol, client);
    int length = modbus_receive(protocol, request);
    if (length <= 0)
        return length == 0 || errno == ETIMEDOUT || errno == EINTR;

    int header = modbus_get_header_length(protocol);
    if (length < header + 1)
        return false;
    unsigned function = request[header];
    bool reading = function == MODBUS_FC_READ_HOLDING_REGISTERS;
    if (!reading && function != MODBUS_FC_WRITE_SINGLE_REGISTER)
        return modbus_reply_exception(protocol, request, MODBUS_EXCEPTION_ILLEGAL_FUNCTION) >= 0;
    if (length != header + 5)
        return modbus_reply_exception(protocol, request, MODBUS_EXCEPTION_ILLEGAL_DATA_VALUE) >= 0;

    unsigned address = (unsigned)request[header + 1] * 256 + request[header + 2];
    unsigned value = (unsigned)request[header + 3] * 256 + request[header + 4];
    bool valid = address < REGISTER_COUNT;
    if (reading)
        valid = valid && value > 0 && value <= MODBUS_MAX_READ_REGISTERS &&
                value <= REGISTER_COUNT - address;
    unsigned unit = request[header - 1];
    bool stimulated = valid && reading && unit == 1 && address == 0 &&
                      counts->changed_registers > 0 && value >= counts->changed_registers;
    const bool held = stimulated && hold_changes && counts->generation > 0;
    unsigned first_value = 0;
    if (stimulated) {
        if (!held) {
            if (counts->generation + counts->changed_registers >= UINT16_MAX)
                return false;
            ++counts->generation;
        }
        first_value = UINT16_MAX - counts->generation;
        for (unsigned index = 0; index < counts->changed_registers; ++index)
            bank->tab_registers[index] = (uint16_t)(first_value - index);
    }
    int sent = modbus_reply(protocol, request, length, bank);
    if (stimulated) {
        for (unsigned index = 0; index < counts->changed_registers; ++index)
            bank->tab_registers[index] = (uint16_t)index;
    }
    if (!valid || sent < 0)
        return sent >= 0;

    if (reading)
        ++counts->reads;
    else
        ++counts->writes;
    struct timespec clock;
    if (clock_gettime(CLOCK_MONOTONIC, &clock) != 0)
        return false;
    uint64_t at = (uint64_t)clock.tv_sec * UINT64_C(1000000000) + (uint64_t)clock.tv_nsec;
    printf("{\"function\":%u,\"address\":%u,\"quantityOrValue\":%u,\"unit\":%u,"
           "\"reads\":%u,\"writes\":%u,\"atNs\":%" PRIu64,
           function, address, value, unit, counts->reads, counts->writes, at);
    if (stimulated)
        printf(",\"generation\":%u,\"changedRegisters\":%u,\"firstValue\":%u",
               counts->generation, counts->changed_registers, first_value);
    if (held)
        printf(",\"held\":true");
    puts("}");
    return true;
}

static int serve(int listener, modbus_t *protocol, modbus_mapping_t *bank, unsigned changed_registers) {
    struct pollfd sockets[CLIENT_LIMIT + 1] = {{.fd = listener, .events = POLLIN}};
    for (unsigned slot = 1; slot <= CLIENT_LIMIT; ++slot)
        sockets[slot] = (struct pollfd){.fd = -1, .events = POLLIN};
    struct counters counts = {.changed_registers = changed_registers};
    int status = EXIT_SUCCESS;
    while (!retiring_signal) {
        if (poll(sockets, CLIENT_LIMIT + 1, 100) < 0) {
            if (errno == EINTR)
                continue;
            status = EXIT_FAILURE;
            break;
        }
        for (unsigned slot = 1; slot <= CLIENT_LIMIT; ++slot) {
            if (sockets[slot].fd < 0 || sockets[slot].revents == 0)
                continue;
            if (sockets[slot].revents & POLLIN && receive_one(protocol, bank, sockets[slot].fd, &counts))
                continue;
            close(sockets[slot].fd);
            sockets[slot].fd = -1;
            --counts.active;
            observe_connections(&counts);
        }
        if (!(sockets[0].revents & POLLIN))
            continue;
        int client = accept(listener, NULL, NULL);
        if (client < 0)
            continue;
        unsigned slot = 1;
        while (slot <= CLIENT_LIMIT && sockets[slot].fd >= 0)
            ++slot;
        if (slot > CLIENT_LIMIT) {
            close(client);
            continue;
        }
        sockets[slot].fd = client;
        ++counts.active;
        observe_connections(&counts);
    }
    for (unsigned slot = 1; slot <= CLIENT_LIMIT; ++slot) {
        if (sockets[slot].fd >= 0)
            close(sockets[slot].fd);
    }
    counts.active = 0;
    observe_connections(&counts);
    return status;
}

static int changed_registers(int argc, char *const argv[]) {
    if (argc == 1)
        return 0;
    if (argc != 3 || strcmp(argv[1], "--changed-registers") != 0)
        return -1;
    if (strcmp(argv[2], "1") == 0)
        return 1;
    if (strcmp(argv[2], "100") == 0)
        return 100;
    return -1;
}

int main(int argc, char *argv[]) {
    int changes = changed_registers(argc, argv);
    if (changes < 0) {
        fputs("Expected --changed-registers with 1 or 100 registers\n", stderr);
        return EXIT_FAILURE;
    }
    if (libmodbus_version_major != 3 || libmodbus_version_minor != 2 || libmodbus_version_micro != 0) {
        fputs("The reference peer requires libmodbus 3.2.0\n", stderr);
        return EXIT_FAILURE;
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    struct sigaction action = {.sa_handler = retire};
    struct sigaction hold = {.sa_handler = hold_input, .sa_flags = SA_RESTART};
    sigemptyset(&action.sa_mask);
    sigemptyset(&hold.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) < 0 || sigaction(SIGINT, &action, NULL) < 0 ||
        sigaction(SIGUSR1, &hold, NULL) < 0 || signal(SIGPIPE, SIG_IGN) == SIG_ERR)
        return EXIT_FAILURE;
    uint16_t port;
    int listener = bind_loopback(&port);
    modbus_t *protocol = modbus_new_tcp("127.0.0.1", 1);
    modbus_mapping_t *bank = modbus_mapping_new(0, 0, REGISTER_COUNT, 0);
    int status = EXIT_FAILURE;
    if (listener >= 0 && protocol && bank && modbus_set_indication_timeout(protocol, 0, 200000) == 0 &&
        modbus_set_byte_timeout(protocol, 0, 200000) == 0) {
        for (unsigned address = 0; address < REGISTER_COUNT; ++address)
            bank->tab_registers[address] = (uint16_t)address;
        printf("{\"mode\":\"tcp\",\"library\":\"3.2.0\",\"port\":%u}\n", (unsigned)port);
        status = serve(listener, protocol, bank, (unsigned)changes);
    }
    if (bank)
        modbus_mapping_free(bank);
    if (protocol)
        modbus_free(protocol);
    if (listener >= 0)
        close(listener);
    if (retiring_signal) {
        action.sa_handler = SIG_DFL;
        if (sigaction(retiring_signal, &action, NULL) != 0)
            return EXIT_FAILURE;
        raise(retiring_signal);
    }
    return status;
}
