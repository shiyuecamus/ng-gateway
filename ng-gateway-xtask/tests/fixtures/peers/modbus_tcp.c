/* Independent libmodbus peer for the SDK and registered Modbus workloads. */
#define _POSIX_C_SOURCE 200809L

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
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

/* Registered cadence for the isolated polling and mixed fixtures. All
 * peers and listeners are owned by this test. A channel has one connection.
 * The independent per-block clock is never advanced to fill a missed slot. */
enum { LANES = 10, UNITS = 10, WORDS = 1000, SPAN = 100, GROUPS = WORDS / SPAN };
struct scanner {
    unsigned lane;
    modbus_t *protocol;
    modbus_mapping_t *bank;
    int listener;
    int active;
    unsigned connections;
    uint64_t release[UNITS][GROUPS];
    unsigned progress[UNITS][GROUPS];
    unsigned before[UNITS][GROUPS];
    uint64_t second[UNITS][GROUPS];
    uint64_t last[UNITS][GROUPS];
};

static bool poll_clock(uint64_t *stamp) {
    struct timespec at;
    if (clock_gettime(CLOCK_MONOTONIC, &at) != 0)
        return false;
    *stamp = (uint64_t)at.tv_sec * UINT64_C(1000000000) + (uint64_t)at.tv_nsec;
    return true;
}

static bool arm(uint64_t *start) {
    FILE *stream = fopen("cadence-start", "r");
    if (!stream)
        return errno == ENOENT;
    uint64_t now;
    bool ok = fscanf(stream, "%" SCNu64, start) == 1 && poll_clock(&now) && *start > now;
    return fclose(stream) == 0 && ok;
}

static bool serve_block(struct scanner *lane, FILE *capture, uint64_t start, uint64_t period,
                        unsigned units, unsigned turns) {
    uint8_t request[MODBUS_TCP_MAX_ADU_LENGTH];
    int n = modbus_receive(lane->protocol, request);
    uint64_t at;
    if (n <= 0) {
        if (n == 0 || errno == EINTR || errno == ETIMEDOUT)
            return true;
        modbus_close(lane->protocol);
        lane->active = -1;
        return true;
    }
    if (!poll_clock(&at) || n != 12 || request[2] != 0 || request[3] != 0 || request[4] != 0 ||
        request[5] != 6 || request[6] < 1 || request[6] > units ||
        request[7] != MODBUS_FC_READ_HOLDING_REGISTERS || request[10] != 0 || request[11] != SPAN) {
        fprintf(stderr, "Unexpected polling request length or scope on lane %u\n", lane->lane);
        return false;
    }
    unsigned unit = request[6] - 1;
    unsigned offset = (unsigned)request[8] * 256 + request[9];
    if (offset >= WORDS || offset % SPAN) {
        fprintf(stderr, "Unregistered polling address %u on %u\n", offset, lane->lane);
        return false;
    }
    unsigned piece = offset / SPAN;
    uint64_t *origin = &lane->release[unit][piece];
    unsigned *next = &lane->progress[unit][piece];
    unsigned turn = 0;
    if (start == 0 || at < start) {
        if (++lane->before[unit][piece] == 2)
            lane->second[unit][piece] = at;
        lane->last[unit][piece] = at;
    }
    if (start != 0 && at >= start) {
        if (!*origin) {
            if (at >= start + period) {
                fprintf(stderr,
                        "No first scheduled request: lane %u unit %u block %u"
                        " origin=%" PRIu64 " last=%" PRIu64 " now=%" PRIu64 " period=%" PRIu64 "\n",
                        lane->lane, unit + 1, piece, start, lane->last[unit][piece], at, period);
                return false;
            }
            *origin = at;
        }
        turn = (unsigned)((at - *origin + period / 2) / period);
        if (turn < turns && turn != *next) {
            fprintf(stderr, "Request sequence changed: lane %u unit %u block %u expected %u saw %u\n",
                    lane->lane, unit + 1, piece, *next, turn);
            return false;
        }
    }
    bool measuring = *origin && turn < turns;
    uint8_t record[8 + 1 + 12 + 2 + SPAN * 2];
    for (unsigned i = 0; i < 8; ++i)
        record[i] = (uint8_t)(at >> (i * 8));
    record[8] = (uint8_t)lane->lane;
    memcpy(record + 9, request, 12);
    record[21] = measuring ? (uint8_t)turn : UINT8_MAX;
    record[22] = measuring ? 1 : 0;
    for (unsigned i = 0; i < SPAN; ++i) {
        uint16_t value =
            measuring ? (uint16_t)((10007 * lane->lane + unit * WORDS + offset + i + 127 * turn) % 32749)
                      : UINT16_MAX;
        lane->bank->tab_registers[offset + i] = value;
        record[23 + 2 * i] = (uint8_t)(value >> 8);
        record[24 + 2 * i] = (uint8_t)value;
    }
    int response = modbus_reply(lane->protocol, request, n, lane->bank);
    if (response != 9 + SPAN * 2) {
        int error = errno;
        fprintf(stderr,
                "Polling reply failure: lane %u unit %u block %u request=%u completed=%u/%u "
                "turn=%u origin=%" PRIu64 " request_time=%" PRIu64 " reply=%d errno=%d\n",
                lane->lane, unit + 1, piece, (unsigned)request[0] * 256 + request[1], *next, turns, turn,
                start, at, response, error);
        return false;
    }
    if (fwrite(record, 1, sizeof(record), capture) != sizeof(record)) {
        fprintf(stderr, "Polling trace failure: lane %u errno=%d\n", lane->lane, errno);
        return false;
    }
    if (measuring)
        ++*next;
    return true;
}

/* An immutable calibration from before the common warm-up. Neither the
 * production polling schedule nor the delivery deadlines are adjusted. */
static bool calibration(const struct scanner *lanes, unsigned count, unsigned units, bool *done) {
    for (unsigned c = 0; c < count; ++c)
        for (unsigned u = 0; u < units; ++u)
            for (unsigned b = 0; b < GROUPS; ++b)
                if (!lanes[c].second[u][b])
                    return true;
    FILE *output = fopen("poll-intent", "wx");
    if (!output)
        return false;
    bool ok = true;
    for (unsigned c = 0; c < count && ok; ++c)
        for (unsigned u = 0; u < units && ok; ++u)
            for (unsigned b = 0; b < GROUPS && ok; ++b)
                ok = fprintf(output, "%" PRIu64 "\n", lanes[c].second[u][b]) > 0;
    if (fclose(output) != 0 || !ok || rename("poll-intent", "poll-phases") != 0)
        return false;
    *done = true;
    return true;
}

static int scheduled(int argc, char **argv) {
    if (argc != 11 && argc != 6)
        return EXIT_FAILURE;
    unsigned count = (unsigned)(argc - 1);
    unsigned ms = !strcmp(argv[0], "100") ? 100 : !strcmp(argv[0], "1000") ? 1000 : 0;
    if (!ms)
        return EXIT_FAILURE;
    unsigned turns = 25000 / ms;
    unsigned units = ms == 100 ? 1 : UNITS;
    uint64_t period = (uint64_t)ms * UINT64_C(1000000);
    struct scanner lanes[LANES] = {0};
    for (unsigned i = 0; i < count; ++i)
        lanes[i].active = lanes[i].listener = -1;
    FILE *capture = fopen("poll.bin", "wbx");
    if (!capture)
        return EXIT_FAILURE;
    bool ok = true;
    for (unsigned i = 0; i < count; ++i) {
        char *end;
        long port = strtol(argv[1 + i], &end, 10);
        if (end == argv[1 + i] || *end || port < 1 || port > 65535) {
            ok = false;
            break;
        }
        struct scanner *lane = &lanes[i];
        lane->lane = LANES - count + i;
        lane->protocol = modbus_new_tcp("127.0.0.1", (int)port);
        lane->bank = modbus_mapping_new(0, 0, WORDS, 0);
        if (!lane->protocol || !lane->bank || modbus_set_indication_timeout(lane->protocol, 0, 200000) ||
            modbus_set_byte_timeout(lane->protocol, 0, 200000) ||
            (lane->listener = modbus_tcp_listen(lane->protocol, 1)) < 0) {
            ok = false;
            break;
        }
    }
    if (ok)
        puts("ready");
    uint64_t start = 0;
    bool calibrated = false;
    while (ok && !retiring_signal) {
        if (!calibrated && !calibration(lanes, count, units, &calibrated)) {
            fprintf(stderr, "Polling calibration failure: %d\n", errno);
            ok = false;
            break;
        }
        if (calibrated && !start && !arm(&start)) {
            fprintf(stderr, "Invalid polling clock: %" PRIu64 "\n", start);
            ok = false;
            break;
        }
        /* Always observe the listener. An extra association is not hidden
         * behind an existing session or mistaken for an orderly close. */
        struct pollfd watch[2 * LANES] = {0};
        for (unsigned i = 0; i < count; i++) {
            watch[i].fd = lanes[i].listener;
            watch[i].events = POLLIN;
            watch[i + count].fd = lanes[i].active;
            watch[i + count].events = POLLIN;
        }
        int n = poll(watch, count * 2, 5);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            fprintf(stderr, "Polling observer failed: %d\n", errno);
            ok = false;
            break;
        }
        for (unsigned i = 0; i < count && ok; i++) {
            struct scanner *lane = &lanes[i];
            if (watch[i].revents) {
                if (!(watch[i].revents & POLLIN)) {
                    fprintf(stderr, "Listener event on lane %u flags=%d\n", lane->lane,
                            watch[i].revents);
                    ok = false;
                    break;
                }
                if (lane->connections) {
                    int flags = fcntl(lane->listener, F_GETFL);
                    if (flags < 0 || fcntl(lane->listener, F_SETFL, flags | O_NONBLOCK) < 0) {
                        fprintf(stderr, "Cannot observe additional association on lane %u\n",
                                lane->lane);
                    } else {
                        int extra = accept(lane->listener, NULL, NULL);
                        if (extra < 0) {
                            fprintf(stderr, "Unexpected listener event on lane %u errno=%d\n",
                                    lane->lane, errno);
                        } else {
                            ++lane->connections;
                            fprintf(stderr, "Second confirmed TCP association on lane %u\n", lane->lane);
                            close(extra);
                        }
                    }
                    ok = false;
                    break;
                }
                lane->active = modbus_tcp_accept(lane->protocol, &lane->listener);
                if (lane->active < 0) {
                    fprintf(stderr, "Accept failed on %u flags=%d errno=%d\n", lane->lane,
                            watch[i].revents, errno);
                    ok = false;
                    break;
                }
                ++lane->connections;
            }
            if (!watch[i + count].revents)
                continue;
            if (watch[i + count].revents & POLLIN) {
                ok = serve_block(lane, capture, start, period, units, turns);
            } else {
                modbus_close(lane->protocol);
                lane->active = -1;
            }
        }
    }
    for (unsigned i = 0; i < count; i++) {
        struct scanner *lane = &lanes[i];
        if (lane->connections != 1)
            ok = false;
        unsigned completed = 0;
        for (unsigned unit = 0; unit < units; unit++)
            for (unsigned j = 0; j < GROUPS; j++)
                completed += lane->progress[unit][j] == turns;
        if (completed != units * GROUPS) {
            fprintf(stderr, "Incomplete polling lane %u completed=%u/%u blocks signal=%d\n", lane->lane,
                    completed, units * GROUPS, (int)retiring_signal);
            ok = false;
        }
        printf("channel %u %u\n", lane->lane, lane->connections);
        if (lane->active >= 0)
            modbus_close(lane->protocol);
        if (lane->protocol)
            modbus_free(lane->protocol);
        if (lane->bank)
            modbus_mapping_free(lane->bank);
        if (lane->listener >= 0)
            close(lane->listener);
    }
    return fclose(capture) == 0 && ok ? EXIT_SUCCESS : EXIT_FAILURE;
}

int main(int argc, char *argv[]) {
    bool polling = argc > 3 && strcmp(argv[1], "--scheduled") == 0;
    int changes = polling ? 0 : changed_registers(argc, argv);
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
    if (polling) return scheduled(argc - 2, argv + 2);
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
