"""Build the native MMS, GOOSE and OPC UA fixtures from pinned upstream sources."""

import json
import shlex
import shutil
import subprocess
import sys
from pathlib import Path

from common import FIXTURES, checkout, run, verify


# Each entry binds a patch and the exact resulting source. Apply in order to a
# disposable copy so native and container builds always start with the same C.
_OPCUA = [
    ("sampling.patch",
     "19f447fe68e0f475fee633f883145998b6c988bf04ea87eb475921e819dc0475",
     "e798fc72592ef40717ea7554d2d5549c3f702802a031c1f1ee0a02a428a923dd"),
]
_SECURITY = [
    ("security.patch",
     "f6730eee22a1fb351edb6a924905c631e1e39c5a4f0df64646e194da6c28233e",
     "b2782a649f57edb8be3bd591d2e3c7c967ba3900c05053c01675d67f7b3078c6"),
]
_MMS = [
    ("report-cost.patch",
     "94bad1e84f6f93ffe25fa0ce98c3ed2844cdeda80ddd037050df8acf5b155f88",
     "25874aadaae4cbc11d08519702e84440bf0c8902bcabe371854ce971039d737d"),
    ("report-dispatch.patch",
     "7fce97d257a6bda90c1df1cded84cb544454a7c9c252bb0c796f4ba5143a8e83",
     "6c8f78d340d8204b0aa2fa6501b61b7c845909134d238f8f1ed6430796ae5907"),
    ("report-wake.patch",
     "b5919f4d73dcfdb6390925d517f0d54e168339de5ec8ba5b763c8ad8fccff3be",
     "5811959161ff77c4e727872b95f10a8c7a06c091b5cc4b04e2b9a479e5ba0ed4"),
]
_CC = ["cc", "-std=gnu11", "-O2", "-Wall", "-Wextra", "-Werror"]


def _publisher(work: Path, fixture: Path, original: str, patches: list[tuple[str, str, str]]) -> Path:
    verify(fixture, original)
    source = work / fixture.name
    shutil.copyfile(fixture, source)
    for name, digest, result in patches:
        patch = fixture.with_name(name)
        verify(patch, digest)
        run(["patch", "-p1", "-F", "0", "-i", patch], work)
        verify(source, result)
    return source


def _configure(source: Path, build: Path, *options: str) -> None:
    run(["cmake", "-G", "Unix Makefiles", "-S", source, "-B", build,
         "-DCMAKE_POLICY_VERSION_MINIMUM=3.5", "-DCMAKE_BUILD_TYPE=Release",
         "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON", "-DCMAKE_INSTALL_LIBDIR=lib",
         f"-DCMAKE_INSTALL_PREFIX={build / 'install'}", *options], source)


def _opcua(source: Path, work: Path, out: Path, env: dict) -> None:
    verify(source / "LICENSE", "fab3dd6bdab226f1c08630b1dd917e11fcb4ec5e1e020e2c16f83a0a13863e85")
    shutil.copyfile(source / "LICENSE", out / "LICENSE-open62541")
    fixture = FIXTURES / "opcua" / "subscription.c"
    build = work / "build"
    prefix = build / "install"
    _configure(source, build, "-DUA_LOGLEVEL=400", "-DUA_ENABLE_SUBSCRIPTIONS=ON",
               "-DUA_ENABLE_DISCOVERY_MULTICAST=OFF", "-DUA_NAMESPACE_ZERO=REDUCED",
               "-DBUILD_SHARED_LIBS=OFF", "-DUA_BUILD_EXAMPLES=OFF", "-DUA_ENABLE_PUBSUB=OFF",
               "-DUA_ENABLE_ENCRYPTION=OPENSSL")
    run(["cmake", "--build", build, "--target", "open62541", "--parallel", "2"], work, env=env)
    run(["cmake", "--install", build], work)
    flags = subprocess.check_output(["pkg-config", "--libs", "--cflags", "openssl"], text=True, timeout=30)
    for name, patches in (("subscription", _OPCUA), ("subscription_secure", _OPCUA + _SECURITY)):
        issuer = _publisher(work, fixture,
                            "95ba783e2aa423d60e3588846ee0572a1a6c64718c49ac048f81c8e0cd841553", patches)
        obj = build / f"{name}.o"
        run([*_CC, "-isystem", prefix / "include", "-I", source / "examples",
             "-c", issuer, "-o", obj], work, env=env)
        run(["cc", obj, prefix / "lib/libopen62541.a", *shlex.split(flags),
             "-lm", "-lpthread", "-o", out / name], work, env=env)


def _iec_build(source: Path, build: Path, *, window=5, publisher=False, tls=False) -> None:
    # The report issuer drives its own event loop. The control and engineering
    # stations need the upstream stack to run its server threads.
    event_mode = "ON" if publisher else "OFF"
    _configure(source, build, "-DBUILD_EXAMPLES=ON", "-DCONFIG_MMS_RAW_MESSAGE_LOGGING=ON",
               f"-DCONFIG_INCLUDE_GOOSE_SUPPORT={event_mode}", f"-DCONFIG_IEC61850_L2_GOOSE={event_mode}",
               "-DCONFIG_IEC61850_L2_SMV=OFF", "-DCONFIG_IEC61850_R_GOOSE=OFF",
               "-DCONFIG_IEC61850_R_SMV=OFF", f"-DCONFIG_MMS_THREADLESS_STACK={event_mode}",
               *(["-DCMAKE_C_FLAGS_RELEASE=-O3 -DNDEBUG -flto"] if publisher else []))
    header = build / "config/stack_config.h"
    text = header.read_text()
    define = "#define CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING "
    if text.splitlines().count(define + "5") != 1:
        raise ValueError("Unexpected default MMS window")
    selected = text.replace(define + "5", define + str(window))
    if selected != text:
        header.write_text(selected)
    run(["cmake", "--build", build, "--target", "iec61850", "--parallel", "2"], source)
    if header.read_text() != selected:
        raise ValueError("MMS window changed during build")
    if tls:
        flags = (build / "hal/CMakeFiles/hal.dir/flags.make").read_text()
        if "-DCONFIG_MMS_SUPPORT_TLS=1" not in flags or "mbedtls-3.6.0" not in flags:
            raise ValueError("HAL was built without the pinned TLS provider")


def _link_iec(source: Path, build: Path, fixture: Path, output: Path, *extra: str) -> None:
    model = {
        "mms_peer_driver.c": "server_example_simple",
        "control_peer_driver.c": "server_example_control",
    }.get(fixture.name)
    # Take the include paths from the same CMake target that compiled the model.
    target = model or "server_example_control"
    commands = json.loads((build / "compile_commands.json").read_text())
    args = next(c["command"] for c in commands
                if Path(c["file"]) == source / "examples" / target / "static_model.c")
    includes = [arg for arg in shlex.split(args) if arg.startswith("-I")]
    # LTO reruns upstream optimization passes at link time. Apply the strict
    # warning policy to our fixture, leaving the library's own diagnostics intact.
    obj = build / f"{output.name}.o"
    run([*_CC, *extra, *includes, "-c", fixture, "-o", obj], build)
    objects = [obj]
    if model:
        model_obj = build / f"{model}.o"
        run(["cc", "-O2", *includes, "-c", source / "examples" / model / "static_model.c",
             "-o", model_obj], build)
        objects.append(model_obj)
    run(["cc", "-O2", "-Wall", "-Wextra", *extra, *objects, build / "src/libiec61850.a",
         build / "hal/libhal.a", "-lpthread", "-lm", "-o", output], build)


def _iec61850(source: Path, work: Path, out: Path, config: dict) -> None:
    verify(source / "COPYING", "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903")
    shutil.copyfile(source / "COPYING", out / "COPYING-libiec61850")
    verify(source / "config/stack_config.h.cmake",
           "9e556c8c879e06602c389cc4e8cfd6b3b347645d82f28943696f6cb0d5216b88")
    verify(source / "examples/server_example_simple/static_model.c",
           "f5eddb7da53c0a9788589dff13cddc945f1ac832f07b888ceffe316a1f45901e")
    verify(source / "examples/server_example_control/static_model.c",
           "93ead66c3a94205e53379d494cb3ff557f51e2c5c7f2d7bdadf1feac31bd9893")
    fixtures = FIXTURES / "iec61850"
    shutil.copy(fixtures / "generate-pki.sh", out)
    reports = _publisher(work, fixtures / "reports.c",
                         "5c9eea5307ef15fc2c9cbd2b25f27375c488d32448812fcc17c72b4edc7b7d17", _MMS)
    publisher = work / "publisher"
    _iec_build(source, publisher, publisher=True)
    _link_iec(source, publisher, reports, out / "reports", "-flto")
    _link_iec(source, publisher, fixtures / "goose_peer_driver.c", out / "goose_peer_driver", "-flto")
    if sys.platform == "linux":
        for name in ("goose_live_peer", "goose_prepared_peer"):
            _link_iec(source, publisher, fixtures / f"{name}.c", out / name, "-flto")

    default = work / "default"
    _iec_build(source, default)
    _link_iec(source, default, fixtures / "mms_peer_driver.c", out / "mms-peer")
    for name in ("engineering_peer_driver", "control_peer_driver", "goose_engineering_peer"):
        _link_iec(source, default, fixtures / f"{name}.c", out / name)
    for window in (1, 2):
        build = work / f"window-{window}"
        _iec_build(source, build, window=window)
        _link_iec(source, build, fixtures / "control_peer_driver.c", out / f"control_peer_window_{window}")

    # CMake enables mbedTLS on directory presence. Only add it after all
    # non-TLS variants have finished using this isolated source tree.
    provider = source / "third_party/mbedtls" / f"mbedtls-{config['tls_version']}"
    checkout(config["tls_repository"], config["tls_commit"], provider)
    verify(provider / "LICENSE", "9b405ef4c89342f5eae1dd828882f931747f71001cfba7d114801039b52ad09b")
    shutil.copyfile(provider / "LICENSE", out / "LICENSE-mbedtls")
    secure = work / "secure"
    _iec_build(source, secure, tls=True)
    _link_iec(source, secure, fixtures / "engineering_peer_driver.c", out / "engineering_tls",
              "-DNG_REFERENCE_NATIVE_TLS=1", "-DCONFIG_MMS_SUPPORT_TLS=1")


def build(name: str, config: dict, work: Path, out: Path) -> None:
    """Build all native fixture variants for one locked protocol family."""
    source = checkout(config["repository"], config["commit"], work / "source")
    if name == "opcua":
        epoch = subprocess.check_output(["git", "log", "-1", "--format=%ct"],
                                        cwd=source, text=True, timeout=30).strip()
        _opcua(source, work, out, {"SOURCE_DATE_EPOCH": epoch})
    elif name == "iec61850":
        _iec61850(source, work, out, config)
    else:
        raise ValueError(f"Unknown event family: {name}")
