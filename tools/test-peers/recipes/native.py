"""Build the Modbus, IEC 104, DNP3 and S7 test stations on Linux or macOS."""

from pathlib import Path
import sys
from zipfile import ZipFile

from common import FIXTURES, checkout, fetch, run, verify


def _modbus(config: dict, work: Path, out: Path) -> None:
    archive = fetch(config["url"], config["sha256"], work / "libmodbus.tar.gz")
    run(["tar", "-xf", archive], work)
    package = f"libmodbus-{config['version']}"
    tree = work / package
    verify(tree / "COPYING.LESSER", config["license_sha256"])
    run(["./configure", "--disable-shared", "--enable-static"], tree)
    run(["make", "-C", "src", "-j2"], tree)
    include = tree / "src"
    library = include / ".libs/libmodbus.a"
    for source, program in [
        ("modbus_tcp.c", f"{package}-peer"),
        ("reference_peer.c", "modbus-driver-peer"),
    ]:
        run([
            "cc", "-std=c11", "-O2", "-I", include, FIXTURES / "modbus" / source,
            library, "-o", out / program,
        ], work)
    # The Rust test harness clears PATH before starting the serial transport.
    bridge = out / "modbus-rtu"
    script = (FIXTURES / "modbus/rtu.py").read_bytes()
    bridge.write_bytes(f"#!{sys.executable} -IB\n".encode() + script)
    bridge.chmod(0o755)


def _iec104(config: dict, work: Path, out: Path) -> None:
    tree = checkout(config["url"], config["commit"], work / "source")
    verify(tree / "COPYING", config["license_sha256"])
    source = tree / "lib60870-C"
    run([
        "cmake", "-S", source, "-B", "build", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        "-DBUILD_EXAMPLES=OFF", "-DBUILD_TESTS=OFF",
    ], work)
    run(["cmake", "--build", "build", "--parallel", "2"], work)
    library, = (work / "build").rglob("*60870.a")
    for name in ("reference_peer", "interrogation_peer", "cadence_peer"):
        run([
            "cc", "-std=c11", "-O2", "-I", source / "src/inc/api",
            "-I", source / "src/hal/inc", "-I", source / "config",
            FIXTURES / "iec104" / f"{name}.c", library, "-lpthread",
            "-o", out / f"iec104-{name}",
        ], work)


def _dnp3_headers(tree: Path, name: str, pin: dict, work: Path) -> Path:
    """Keep CMake offline and reject any discrepancy with upstream's own URL."""
    declaration = (tree / "deps" / f"{name}.cmake").read_text().splitlines()
    urls = [line.strip()[4:].strip() for line in declaration if line.strip().startswith("URL ")]
    if urls != [pin["url"]]:
        raise ValueError(f"Unexpected OpenDNP3 dependency source for {name}: {urls}")
    source = fetch(pin["url"], pin["sha256"], work / f"{name}.zip")
    folder = f"{name}-{Path(pin['url']).stem}"
    with ZipFile(source) as archive:
        if not 1 <= len(archive.infolist()) <= 4096:
            raise ValueError(f"Unexpected number of entries in {source}")
        seen = set()
        size = 0
        for item in archive.infolist():
            parts = item.filename.rstrip("/").split("/")
            key = item.filename.rstrip("/").casefold()
            size += item.file_size
            if (parts[0] != folder or any(p in ("", ".", "..") for p in parts)
                    or key in seen or size > 32 * 1024 * 1024
                    or (item.external_attr >> 16) & 0o170000 not in (0, 0o040000, 0o100000)):
                raise ValueError(f"Invalid {name} archive member: {item.filename}")
            seen.add(key)
        archive.extractall(work)
    return work / folder


def _dnp3(config: dict, work: Path, out: Path) -> None:
    tree = checkout(config["url"], config["commit"], work / "source")
    verify(tree / "LICENSE", config["license_sha256"])
    args = [
        "cmake", "-S", tree, "-B", "build", "-DCMAKE_BUILD_TYPE=Release",
        "-DDNP3_STATIC_LIBS=ON", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        "-DDNP3_EXAMPLES=OFF", "-DDNP3_TESTS=OFF", "-DFETCHCONTENT_FULLY_DISCONNECTED=ON",
    ]
    for name in ("asio", "exe4cpp", "ser4cpp"):
        headers = _dnp3_headers(tree, name, config["headers"][name], work)
        args.append(f"-DFETCHCONTENT_SOURCE_DIR_{name.upper()}={headers}")
    run(args, work)
    run(["cmake", "--build", "build", "--target", "opendnp3", "--parallel", "2"], work)
    library, = (work / "build").rglob("libopendnp3.a")
    run([
        "c++", "-std=c++14", "-O2", "-I", tree / "cpp/lib/include",
        FIXTURES / "dnp3/reference_peer.cpp", library, "-lpthread", "-o", out / "opendnp3-peer",
    ], work)


def _s7(config: dict, work: Path, out: Path) -> None:
    archive = fetch(config["url"], config["sha256"], work / "snap7.7z")
    darwin = sys.platform == "darwin"
    folder = f"snap7-full-{config['version']}"
    run([
        "tar" if darwin else "bsdtar", "-xf", archive, f"{folder}/src",
        f"{folder}/examples/plain-c/snap7.h", f"{folder}/lgpl-3.0.txt",
    ], work)
    tree = work / folder
    verify(tree / "lgpl-3.0.txt", config["license_sha256"])
    includes = [tree / "src" / d for d in ("core", "sys", "lib")]
    units = sorted(file for root in includes for file in root.glob("*.cpp"))
    if len(units) != 12:
        raise ValueError(f"Expected 12 Snap7 translation units, got {len(units)}")

    # The fixture uses dladdr to report which copy of Snap7 was loaded.
    if darwin:
        library = "libsnap7.dylib"
        flags = ["-dynamiclib", f"-Wl,-install_name,@rpath/{library}"]
        search = "@loader_path"
    else:
        library = "libsnap7.so"
        flags = ["-shared", f"-Wl,-soname,{library}"]
        search = "$ORIGIN"
    run([
        "c++", "-std=c++11", "-O2", "-fPIC", *flags, *(f"-I{d}" for d in includes),
        *units, "-lpthread", "-o", out / library,
    ], work)
    run([
        "cc", "-std=c11", "-O2", "-I", tree / "examples/plain-c",
        FIXTURES / "s7/snap7_peer.c", "-L", out, "-lsnap7", f"-Wl,-rpath,{search}",
        "-ldl", "-o", out / "snap7-peer",
    ], work)


def build(name: str, config: dict, work: Path, out: Path) -> None:
    """Build one family from its peers.toml table in a private work directory."""
    recipes = {"modbus": _modbus, "iec104": _iec104, "dnp3": _dnp3, "s7": _s7}
    recipes[name](config, work.resolve(), out.resolve())
