/* Independent native oracle. ADU/CRC parsing, responses and memory writes belong to libmodbus. */
#define _POSIX_C_SOURCE 200809L
#include <modbus.h>
#include <arpa/inet.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv) {
    int serial = argc == 3 && strcmp(argv[1], "rtu") == 0;
    modbus_t *ctx = serial ? modbus_new_rtu(argv[2], 9600, 'N', 8, 2)
                           : modbus_new_tcp("127.0.0.1", 0);
    if (!ctx) return 2;
    if (modbus_set_slave(ctx, 1) < 0) return 3;
    modbus_mapping_t *map = modbus_mapping_new(65536, 65536, 65536, 65536);
    if (!map) return 4;
    for (unsigned i = 0; i < 65536; i++) {
        map->tab_registers[i] = (uint16_t)i;
        map->tab_input_registers[i] = (uint16_t)(i ^ 0x1234);
        map->tab_bits[i] = (uint8_t)(i % 2);
        map->tab_input_bits[i] = (uint8_t)(!(i % 2));
    }
    for (unsigned i = 0; i < 136; i++) map->tab_registers[65400 + i] = (uint16_t)(0x1200 + i);
    int listener = -1;
    if (serial) {
        if (modbus_connect(ctx) < 0) { perror("rtu connect"); return 5; }
        printf("{\"fixture\":\"modbus-driver-reference\",\"mode\":\"rtu\",\"library\":\"%s\",\"ready\":true}\n",
               LIBMODBUS_VERSION_STRING);
    } else {
        listener = modbus_tcp_listen(ctx, 1);
        if (listener < 0) return 6;
        struct sockaddr_in address; socklen_t length = sizeof address;
        if (getsockname(listener, (struct sockaddr *)&address, &length) < 0) return 7;
        printf("{\"fixture\":\"modbus-driver-reference\",\"mode\":\"tcp\",\"library\":\"%s\",\"port\":%u}\n",
               LIBMODBUS_VERSION_STRING, ntohs(address.sin_port));
    }
    fflush(stdout);
    unsigned reads = 0, writes = 0;
    do {
        if (!serial && modbus_tcp_accept(ctx, &listener) < 0) break;
        unsigned active = 1;
        printf("{\"active\":%u}\n", active); fflush(stdout);
        for (;;) {
            uint8_t request[MODBUS_MAX_ADU_LENGTH];
            int length = modbus_receive(ctx, request);
            if (length <= 0) { if (serial && (errno == EINTR || errno == ETIMEDOUT)) continue; break; }
            int header = modbus_get_header_length(ctx);
            unsigned function = request[header];
            unsigned address = ((unsigned)request[header + 1] << 8) | request[header + 2];
            unsigned quantity = ((unsigned)request[header + 3] << 8) | request[header + 4];
            if (function <= 4) reads++; else writes++;
            struct timespec time;
            if (clock_gettime(CLOCK_MONOTONIC, &time) != 0) return 8;
            printf("{\"function\":%u,\"address\":%u,\"quantityOrValue\":%u,\"reads\":%u,\"writes\":%u,\"atNs\":%llu}\n",
                function, address, quantity, reads, writes,
                (unsigned long long)time.tv_sec * 1000000000ULL + (unsigned long long)time.tv_nsec);
            fflush(stdout);
            if (modbus_reply(ctx, request, length, map) < 0) break;
        }
        active = 0;
        printf("{\"active\":%u,\"reads\":%u,\"writes\":%u}\n", active, reads, writes); fflush(stdout);
        modbus_close(ctx);
    } while (!serial);
    if (listener >= 0) close(listener);
    modbus_mapping_free(map);
    modbus_free(ctx);
    return 0;
}
