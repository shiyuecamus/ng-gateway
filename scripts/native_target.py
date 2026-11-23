"""Native executable targets shipped by the gateway packagers."""

TARGETS = {
    "aarch64-apple-darwin": ("Darwin", "arm64"),
    "x86_64-apple-darwin": ("Darwin", "x86_64"),
    "aarch64-unknown-linux-gnu": ("Linux", "aarch64"),
    "x86_64-unknown-linux-gnu": ("Linux", "x86_64"),
}


def matches_target(header, target):
    """Check the CPU and object format of a little-endian 64-bit native image."""
    if len(header) < 64:
        return False
    system, machine = TARGETS[target]
    if system == "Linux":
        expected = 183 if machine == "aarch64" else 62
        return header[:6] == b"\x7fELF\x02\x01" and int.from_bytes(header[18:20], "little") == expected
    expected = 0x0100000C if machine == "arm64" else 0x01000007
    return header[:4] == b"\xcf\xfa\xed\xfe" and int.from_bytes(header[4:8], "little") == expected
