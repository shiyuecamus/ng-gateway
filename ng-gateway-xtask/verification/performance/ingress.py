"""Read bounded ingress observations and summarize their latency samples."""

from check import require
from execution import MAXIMUM_LOG_BYTES

INGRESS_HEADER = b"publication_offset_ns\tingress_latency_ns\taccepted\tfailed\n"
ALLOCATING_INGRESS_HEADER = INGRESS_HEADER.rstrip(b"\n") + b"\tallocation_requests\tallocated_bytes\n"
SCANNED_INGRESS_HEADER = (ALLOCATING_INGRESS_HEADER.rstrip(b"\n")
                         + b"\tcoverage_checks\tcoverage_dispositions\tpoint_key_copy_bytes\n")
IDENTIFIED_INGRESS_HEADER = b"batch_id\t" + SCANNED_INGRESS_HEADER
MAXIMUM_INGRESS_BATCHES = 131_072
NANOSECONDS_PER_SECOND = 10**9


def distribution(samples):
    """Report exact nearest-rank summaries with the complete raw samples retained."""
    ordered = sorted(samples)
    count = len(ordered)
    return {
        f"p{quantile}_ns": ordered[(quantile * count + 99) // 100 - 1]
        for quantile in (50, 95, 99, 100)
    }


def ingress_samples(path, observation):
    """Recover committed counts and nearest-rank latency from one observer window."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, f"Ingress observations exceed their size limit: {path}")
    warmup = observation["warmup_seconds"] * NANOSECONDS_PER_SECOND
    duration = observation["measurement_seconds"] * NANOSECONDS_PER_SECOND
    accepted = failed = allocation_requests = allocated_bytes = 0
    coverage_checks = coverage_dispositions = point_key_copy_bytes = 0
    latencies = []
    committed_ids = []
    with path.open("rb") as stream:
        header = stream.readline()
        identified = header == IDENTIFIED_INGRESS_HEADER
        widths = {INGRESS_HEADER: 4, ALLOCATING_INGRESS_HEADER: 6, SCANNED_INGRESS_HEADER: 9}
        require(identified or header in widths, f"Unexpected ingress observation columns: {path}")
        width = widths[SCANNED_INGRESS_HEADER if identified else header]
        columns_per_row = width + int(identified)
        for batch, line in enumerate(stream, 1):
            columns = line.removesuffix(b"\n").split(b"\t")
            require(batch <= MAXIMUM_INGRESS_BATCHES and line.endswith(b"\n") and len(columns) == columns_per_row
                    and all(len(column) <= 20 and column.isdigit() for column in columns),
                    f"Invalid ingress observation at batch {batch}: {path}")
            if identified:
                require(columns[0] == str(batch).encode(), f"Ingress batch identity differs at row {batch}: {path}")
                columns = columns[1:]
            offset, latency, committed, unavailable, *resources = map(int, columns)
            require(warmup <= offset < warmup + duration and committed + unavailable > 0,
                    f"Ingress observation has invalid publication time or count at batch {batch}: {path}")
            accepted += committed
            failed += unavailable
            if width >= 6:
                requests, bytes_requested = resources[:2]
                require((requests == 0) == (bytes_requested == 0) and bytes_requested >= requests,
                        f"Invalid actual allocator counters at batch {batch}: {path}")
                allocation_requests += requests
                allocated_bytes += bytes_requested
            if width == 9:
                checks, dispositions, key_bytes = resources[2:]
                require(checks == dispositions == committed + unavailable,
                        f"Actual coverage visits disagree with batch {batch}: {path}")
                coverage_checks += checks
                coverage_dispositions += dispositions
                point_key_copy_bytes += key_bytes
            if committed:
                latencies.append(latency)
                if identified:
                    committed_ids.append(batch)
    require(latencies, f"Ingress observation has no accepted batches: {path}")
    result = {"accepted": accepted, "failed": failed, "duration_ns": duration, **distribution(latencies)}
    if width >= 6:
        result.update(allocation_requests=allocation_requests, allocated_bytes=allocated_bytes)
    if width == 9:
        result.update(coverage_checks=coverage_checks, coverage_dispositions=coverage_dispositions,
                      point_key_copy_bytes=point_key_copy_bytes)
    if identified:
        result["committed_batch_ids"] = committed_ids
    return result
