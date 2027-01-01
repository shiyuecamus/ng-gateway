/* The pinned ab_server uses INADDR_ANY once for its only TCP listener.
 * Restrict this test build to loopback without editing the archived implementation. */
#ifndef NG_REFERENCE_LOOPBACK_H
#define NG_REFERENCE_LOOPBACK_H

#include <arpa/inet.h>
#include <netinet/in.h>

#undef INADDR_ANY
#define INADDR_ANY htonl(INADDR_LOOPBACK)

#endif
