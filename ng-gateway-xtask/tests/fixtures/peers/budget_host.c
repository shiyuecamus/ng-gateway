/* Independent ABI owner for the SDK storage consumer. No Gateway library is linked. */
#include "sdk.h"
#include <inttypes.h>
#include <stdbool.h>
#include <stdatomic.h>
#include <stdio.h>

typedef uint32_t (*Observer)(void *, NgBudgetUsage);
extern uint32_t ng_observe_sdk_storage(NgHostBudget, Observer, void *);

typedef struct {
    uint64_t limit;
    _Atomic uint64_t used;
    _Atomic uint64_t references;
    _Atomic uint64_t charged;
    _Atomic uint64_t released;
    _Atomic uint64_t observed;
    _Atomic uint64_t observations;
    _Atomic uint64_t retained;
    _Atomic uint64_t dropped;
    atomic_bool closed;
    atomic_bool violation;
} Owner;

static uint32_t retain(void *context) {
    Owner *owner = context;
    if (atomic_load(&owner->closed)) return NG_STATUS_RESOURCE_RETIRED;
    atomic_fetch_add(&owner->references, 1);
    atomic_fetch_add(&owner->retained, 1);
    return NG_STATUS_OK;
}

static uint32_t subtract(Owner *owner, _Atomic uint64_t *counter, uint64_t n) {
    uint64_t before = atomic_load(counter);
    do {
        if (before < n) {
            atomic_store(&owner->violation, true);
            return NG_STATUS_INVALID_BUFFER;
        }
    } while (!atomic_compare_exchange_weak(counter, &before, before - n));
    return NG_STATUS_OK;
}

static uint32_t release(void *context) {
    Owner *owner = context;
    atomic_fetch_add(&owner->dropped, 1);
    return subtract(owner, &owner->references, 1);
}

static uint32_t reserve(void *context, uint64_t bytes) {
    Owner *owner = context;
    if (atomic_load(&owner->closed)) return NG_STATUS_RESOURCE_RETIRED;
    if (!atomic_load(&owner->references)) {
        atomic_store(&owner->violation, true);
        return NG_STATUS_INVALID_BUFFER;
    }
    uint64_t before = atomic_load(&owner->used);
    do {
        if (before > owner->limit || bytes > owner->limit - before) return NG_STATUS_RESOURCE_LIMIT;
    } while (!atomic_compare_exchange_weak(&owner->used, &before, before + bytes));
    atomic_fetch_add(&owner->charged, bytes);
    return NG_STATUS_OK;
}

static uint32_t relinquish(void *context, uint64_t bytes) {
    Owner *owner = context;
    atomic_fetch_add(&owner->released, bytes);
    return subtract(owner, &owner->used, bytes);
}

static NgBudgetUsage usage(void *context) {
    Owner *owner = context;
    return (NgBudgetUsage){.limit = owner->limit, .used = atomic_load(&owner->used)};
}

static uint32_t observe(void *context, NgBudgetUsage reported) {
    Owner *owner = context;
    atomic_fetch_add(&owner->observations, 1);
    atomic_store(&owner->observed, reported.used);
    if (reported.used != atomic_load(&owner->used) || reported.limit != owner->limit ||
        reported.used < 2048 || reported.used > reported.limit || !atomic_load(&owner->references))
        return NG_STATUS_INVALID_BUFFER;
    return NG_STATUS_OK;
}

static bool drained(const Owner *owner) {
    return !atomic_load(&owner->violation) && !atomic_load(&owner->used) &&
           !atomic_load(&owner->references) && atomic_load(&owner->retained) == atomic_load(&owner->dropped) &&
           atomic_load(&owner->charged) == atomic_load(&owner->released);
}

int main(void) {
    Owner owner = {.limit = 32768};
    NgHostBudget host = {.context = &owner, .generation = 1, .retain_context = retain,
                         .release_context = release, .reserve = reserve, .relinquish = relinquish,
                         .usage = usage};
    if (ng_observe_sdk_storage(host, observe, &owner) != NG_STATUS_OK ||
        !drained(&owner) || owner.observations != 1 || !owner.retained) return 1;
    /* Derive the boundary from the first live allocation in this image. */
    Owner exact = {.limit = atomic_load(&owner.observed)};
    host.context = &exact;
    if (ng_observe_sdk_storage(host, observe, &exact) != NG_STATUS_OK ||
        exact.observed != exact.limit || exact.observations != 1 ||
        !exact.retained || !drained(&exact)) return 4;
    Owner short_by_one = {.limit = exact.limit - 1};
    host.context = &short_by_one;
    uint32_t shortage = ng_observe_sdk_storage(host, observe, &short_by_one);
    if (shortage != NG_STATUS_RESOURCE_LIMIT || short_by_one.observations ||
        !short_by_one.retained || !drained(&short_by_one)) return 5;
    Owner small = {.limit = 64};
    host.context = &small;
    uint32_t limited = ng_observe_sdk_storage(host, observe, &small);
    if (limited != NG_STATUS_RESOURCE_LIMIT || !drained(&small) || small.observations || !small.retained) return 2;
    atomic_store(&owner.closed, true);
    host.context = &owner;
    uint32_t retired = ng_observe_sdk_storage(host, observe, &owner);
    if (retired != NG_STATUS_RESOURCE_RETIRED || !drained(&owner) || owner.observations != 1) return 3;
    printf("{\"observed\":%" PRIu64 ",\"charged\":%" PRIu64 ",\"released\":%" PRIu64
           ",\"exact_limit\":%" PRIu64 ",\"exact_observed\":%" PRIu64
           ",\"exact_charged\":%" PRIu64 ",\"exact_released\":%" PRIu64
           ",\"short_limit\":%" PRIu64 ",\"short_status\":%" PRIu32
           ",\"short_charged\":%" PRIu64 ",\"short_released\":%" PRIu64
           ",\"retained\":%" PRIu64 ",\"dropped\":%" PRIu64 ",\"limited\":%" PRIu32
           ",\"retired\":%" PRIu32 "}\n", atomic_load(&owner.observed), atomic_load(&owner.charged),
           atomic_load(&owner.released), exact.limit, atomic_load(&exact.observed),
           atomic_load(&exact.charged), atomic_load(&exact.released), short_by_one.limit, shortage,
           atomic_load(&short_by_one.charged), atomic_load(&short_by_one.released),
           atomic_load(&owner.retained), atomic_load(&owner.dropped),
           limited, retired);
    return 0;
}
