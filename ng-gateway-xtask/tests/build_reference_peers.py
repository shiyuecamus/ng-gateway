"""Build independent native protocol peers used by the system and performance gates."""
import argparse
import hashlib
import json
import shlex
import shutil
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[2]
MODBUS_SHA256 = "72239f319b9b8483e3d393c5a60865d734fcff18a8abbb2486e389834a2f6ef1"
IEC104_COMMIT = "7a388e3e133999e1ca77ba7521d55d074b7cd2bc"


def build_modbus(work, output):
    archive = work / "libmodbus.tar.gz"
    subprocess.run(["curl", "-fsSL", "--retry", "2", "-o", archive,
                    "https://github.com/stephane/libmodbus/releases/download/v3.2.0/libmodbus-3.2.0.tar.gz"], check=True)
    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != MODBUS_SHA256:
            raise ValueError("libmodbus source digest mismatch")
    with tarfile.open(archive) as source:
        source.extractall(work, filter="data")
    source = work / "libmodbus-3.2.0"
    subprocess.run(["./configure", "--disable-shared", "--enable-static"], cwd=source, check=True)
    subprocess.run(["make", "-C", "src", "-j", "2"], cwd=source, check=True)
    for fixture, binary in [(ROOT / "ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c", "libmodbus-3.2.0-peer"),
                            (ROOT / "ng-gateway-southward/modbus/tests/fixtures/reference_peer.c", "modbus-driver-peer")]:
        subprocess.run(["cc", "-std=c11", "-O2", "-I", source / "src", fixture,
                        source / "src/.libs/libmodbus.a", "-o", output / binary], check=True)


def build_iec104(work, output):
    checkout = work / "lib60870"
    subprocess.run(["git", "clone", "--quiet", "--depth", "1", "--branch", "v2.4.1",
                    "https://github.com/mz-automation/lib60870.git", checkout], check=True)
    if subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=checkout, text=True).strip() != IEC104_COMMIT:
        raise ValueError("lib60870 source identity mismatch")
    source, build = checkout / "lib60870-C", work / "build"
    subprocess.run(["cmake", "-S", source, "-B", build, "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
                    "-DBUILD_EXAMPLES=OFF", "-DBUILD_TESTS=OFF"], check=True)
    subprocess.run(["cmake", "--build", build, "--parallel", "2"], check=True)
    archives = list(build.rglob("*60870.a"))
    if len(archives) != 1:
        raise ValueError(f"Expected one static lib60870 archive, got {archives}")
    for name in ("reference_peer", "interrogation_peer"):
        fixture = ROOT / f"ng-gateway-protocols/iec104/tests/fixtures/{name}.c"
        subprocess.run(["cc", "-std=c11", "-O2", "-I", source / "src/inc/api", "-I", source / "src/hal/inc",
                        "-I", source / "config", fixture, archives[0], "-lpthread", "-o", output / f"iec104-{name}"], check=True)


def checkout(work, name, url, commit):
    source = work / name
    subprocess.run(["git", "init", "--quiet", source], check=True)
    subprocess.run(["git", "-C", source, "fetch", "--quiet", "--depth=1", url, commit], check=True)
    subprocess.run(["git", "-C", source, "checkout", "--quiet", "--detach", "FETCH_HEAD"], check=True)
    if subprocess.check_output(["git", "-C", source, "rev-parse", "HEAD"], text=True).strip() != commit:
        raise ValueError(f"{name} source commit mismatch")
    return source


def build_dnp3(work, output):
    source = checkout(work, "opendnp3", "https://github.com/dnp3/opendnp3.git",
                      "26b4c01e4839bbbda8866655e086471c4917ee53")
    build = work / "dnp3-build"
    subprocess.run(["cmake", "-S", source, "-B", build, "-DCMAKE_BUILD_TYPE=Release", "-DDNP3_STATIC_LIBS=ON",
                    "-DCMAKE_POLICY_VERSION_MINIMUM=3.5", "-DDNP3_EXAMPLES=OFF", "-DDNP3_TESTS=OFF"], check=True)
    subprocess.run(["cmake", "--build", build, "--target", "opendnp3", "-j", "2"], check=True)
    library, = build.rglob("libopendnp3.a")
    subprocess.run(["c++", "-std=c++14", "-O2", "-I", source / "cpp/lib/include",
                    ROOT / "ng-gateway-southward/dnp3/tests/fixtures/reference_peer.cpp", library,
                    "-lpthread", "-o", output / "opendnp3-peer"], check=True)


def build_ethernet_ip(work, output):
    source = checkout(work, "libplctag", "https://github.com/libplctag/libplctag.git",
                      "7712ed7f1ee05ba0ebfca641b3f5c43da52a66ed")
    fixture = ROOT / "ng-gateway-southward/ethernet-ip/tests/fixtures/cip-scalar-reference"
    products = (work / "cip").resolve()
    subprocess.run(["python3", fixture / "build.py", "--source", source, "--output", products], check=True)
    qualified = json.loads((products / "reference-manifest.json").read_bytes())["variants"]
    for variant in ("counted", "direct", "packed"):
        executable = Path(qualified[variant]["binary"]).resolve(strict=True)
        if not executable.is_relative_to(products) or hashlib.sha256(executable.read_bytes()).hexdigest() != qualified[variant]["sha256"]:
            raise ValueError(f"EtherNet/IP {variant} executable differs from the qualified build")
        shutil.copy2(executable, output / ("cip-" + variant + "-peer"))


def build_s7(work, output):
    archive = work / "snap7.7z"
    subprocess.run(["curl", "-fsSL", "--retry", "2", "-o", archive,
                    "https://downloads.sourceforge.net/project/snap7/1.4.2/snap7-full-1.4.2.7z"], check=True)
    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != "1f4270cde8684957770a10a1d311c226e670d9589c69841a9012e818f7b9f80e":
            raise ValueError("Snap7 source digest mismatch")
    source = work / "snap7-full-1.4.2"
    if shutil.which("bsdtar") or sys.platform == "darwin":
        subprocess.run([shutil.which("bsdtar") or "tar", "-xf", archive, "-C", work,
                        source.name + "/src", source.name + "/examples/plain-c/snap7.h"], check=True)
    else:
        subprocess.run([shutil.which("7zz") or "7z", "x", "-y", "-o" + str(work), archive], check=True)
    mac = sys.platform == "darwin"
    library = "libsnap7.dylib" if mac else "libsnap7.so"
    includes = [flag for d in ("core", "sys", "lib") for flag in ("-I", source / "src" / d)]
    objects = sorted((source / "src").glob("*/*.cpp"))
    flags = ["-dynamiclib", "-Wl,-install_name,@rpath/" + library] if mac else ["-shared", "-Wl,-soname," + library]
    subprocess.run(["c++", "-std=c++11", "-O2", "-fPIC", *flags, *includes, *objects,
                    "-lpthread", "-o", output / library], check=True)
    rpath = "@loader_path" if mac else "$ORIGIN"
    subprocess.run(["cc", "-std=c11", "-O2", "-I", source / "examples/plain-c",
                    ROOT / "ng-gateway-southward/s7/tests/fixtures/snap7_peer.c", "-L", output, "-lsnap7",
                    "-Wl,-rpath," + rpath, "-ldl", "-o", output / "snap7-peer"], check=True)


def build_mms(work, output, *, tls=False):
    source = checkout(work, "libiec61850", "https://github.com/mz-automation/libiec61850.git",
                      "a13961110b8238d2d8ea577c1fb7592ba3017ad8")
    if tls:
        checkout(source / "third_party/mbedtls", "mbedtls-3.6.0", "https://github.com/Mbed-TLS/mbedtls.git",
                 "2ca6c285a0dd3f33982dd57299012dacab1ff206")
    build = work / "mms-build"
    subprocess.run(["cmake", "-G", "Unix Makefiles", "-S", source, "-B", build, "-DBUILD_EXAMPLES=ON",
                    "-DCONFIG_INCLUDE_GOOSE_SUPPORT=OFF", "-DCONFIG_IEC61850_L2_GOOSE=OFF",
                    "-DCONFIG_IEC61850_L2_SMV=OFF", "-DCONFIG_IEC61850_R_GOOSE=OFF", "-DCONFIG_IEC61850_R_SMV=OFF",
                    "-DCONFIG_MMS_RAW_MESSAGE_LOGGING=ON", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5"], check=True)
    subprocess.run(["cmake", "--build", build, "--target", "iec61850", "-j", "2"], check=True)
    if tls:
        return
    flags = (build / "examples/server_example_simple/CMakeFiles/server_example_simple.dir/flags.make").read_text()
    includes = shlex.split(next(line.partition("=")[2] for line in flags.splitlines() if line.startswith("C_INCLUDES =")))
    subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", *includes,
                    ROOT / "ng-gateway-protocols/iec61850/tests/fixtures/mms_peer_driver.c",
                    source / "examples/server_example_simple/static_model.c", build / "src/libiec61850.a",
                    build / "hal/libhal.a", "-lpthread", "-lm", "-o", output / "mms-peer"], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    builders = {"modbus": build_modbus, "iec104": build_iec104, "dnp3": build_dnp3, "ethernet-ip": build_ethernet_ip, "s7": build_s7, "iec61850": build_mms}
    parser.add_argument("--peer", choices=builders, action="append", help="Build only the selected reference(s)")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix="gateway-reference-peers-") as work:
        for name in args.peer or builders:
            builders[name](Path(work), args.output.resolve())


if __name__ == "__main__":
    main()
