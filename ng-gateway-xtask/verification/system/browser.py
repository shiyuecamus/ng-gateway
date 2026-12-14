"""Prepare independent protocol stacks and exercise every Gateway Playwright journey."""
from datetime import UTC, datetime
import hashlib
import os
from pathlib import Path
import platform
import shlex
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
from zipfile import ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import PROTOCOL_TESTS, toolchain
from catalogue import read_json
from evidence import ROOT, digest, evaluate, require
from execution import retain_summary, run_recorded
from system.peers import BrowserFailure, TARGET, kafka_peer, pulsar_peer, run_playwright, tools_environment

sys.path.insert(0, str(PROTOCOL_TESTS))
from build_reference_peers import build_mms, checkout


def fetch(url, path):
    subprocess.run(["curl", "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
                    "--silent", "--show-error", "--fail", "--location", "--max-time", "240",
                    "--output", path, url], check=True, timeout=770)


def logix(work):
    work.mkdir()
    fixture = ROOT / "ng-gateway-southward/ethernet-ip/tests/fixtures/logix-reference"
    spec = read_json(fixture / "qualification.json")
    family = {"Darwin": "osx", "Linux": "linux"}[platform.system()]
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x64"}[platform.machine()]
    fetch("https://dotnetcli.blob.core.windows.net/dotnet/release-metadata/8.0/releases.json", work / "releases.json")
    archive, = [file for release in read_json(work / "releases.json")["releases"]
                for sdk in release["sdks"] if sdk["version"] == spec["sdk_version"] for file in sdk["files"]
                if file["rid"] == f"{family}-{arch}" and file["url"].endswith("tar.gz")]
    require(archive["url"].startswith(f"https://builds.dotnet.microsoft.com/dotnet/Sdk/{spec['sdk_version']}/"),
            "Unexpected reference SDK origin")
    zipped = work / "dotnet.tgz"
    fetch(archive["url"], zipped)
    with zipped.open("rb") as pkg:
        require(hashlib.file_digest(pkg, "sha512").hexdigest() == archive["hash"].lower(),
                "Reference SDK archive changed")
    sdk = work / "sdk"
    with tarfile.open(zipped) as tar:
        tar.extractall(sdk, filter="data")
    source = checkout(work, "upstream", spec["repository"], spec["commit"])
    env = {"DOTNET_ROOT": str(sdk), "DOTNET_CLI_HOME": str(work / "cli"), "NUGET_PACKAGES": str(work / "packages"),
           "DOTNET_NOLOGO": "1", "DOTNET_CLI_TELEMETRY_OPTOUT": "1", "DOTNET_CLI_DO_NOT_USE_MSBUILD_SERVER": "1",
           "UseSharedCompilation": "false", "MSBUILDDISABLENODEREUSE": "1", "DOTNET_GENERATE_ASPNET_CERTIFICATE": "false"}
    output = work / "result"
    subprocess.run([sys.executable, "-B", fixture / "build.py", "--source", source, "--dotnet", sdk / "dotnet",
                    "--output", output], env={**os.environ, **env}, check=True, timeout=600)
    return {**env, "NG_EIP_LOGIX_REFERENCE_MANIFEST": str(output / "reference-manifest.json")}


def mms(work, tls):
    work.mkdir()
    build_mms(work, work, tls=tls)
    source = work / "libiec61850"
    build = work / "mms-build"
    example = source / "examples/server_example_control"
    fixtures = ROOT / "ng-gateway-protocols/iec61850/tests/fixtures"
    flags = (build / "examples/server_example_control/CMakeFiles/server_example_control.dir/flags.make").read_text()
    includes = shlex.split(next(line.partition("=")[2] for line in flags.splitlines() if line.startswith("C_INCLUDES =")))
    options = ["-DNG_REFERENCE_NATIVE_TLS=1", "-DCONFIG_MMS_SUPPORT_TLS=1"] if tls else []
    peers = ["engineering_peer_driver"] if tls else ["engineering_peer_driver", "control_peer_driver", "goose_engineering_peer"]
    for peer in peers:
        model = [example / "static_model.c"] if peer == "control_peer_driver" else []
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", *options, *includes,
                        "-I" + str(example), fixtures / (peer + ".c"), *model,
                        build / "src/libiec61850.a", build / "hal/libhal.a", "-lpthread", "-lm",
                        "-o", work / peer], check=True, timeout=180)
    if tls:
        return {"NG_IEC61850_NATIVE_TLS_PEER": str(work / "engineering_peer_driver")}
    return {"NG_IEC61850_PEER_BIN": str(work / "mms-peer"), "NG_IEC61850_PEER_SOURCE": str(source),
            "NG_IEC61850_CONTROL_PEER_BIN": str(work / "control_peer_driver"),
            "NG_IEC61850_GOOSE_ENGINEERING_PEER": str(work / "goose_engineering_peer"),
            "NG_IEC61850_ENGINEERING_PEER_BIN": str(work / "engineering_peer_driver")}


def namespaces(work):
    origin = read_json(ROOT / "ng-gateway-protocols/iec61850/assets/nsd/2017B6/provenance.json")
    inputs = {f"IEC_61850-{part}.NSD.2007B6.Light": [f"IEC_61850-{part}_2007B6.nsd"] for part in ("7-2", "7-3", "7-4")}
    profile = "IEC_61850-8-1.NSD.2003A4.Light"
    inputs[profile] = ["IEC_61850-8-1_2003A4.snsd", "ApplicableServiceNS.AppNS"]
    sources = {}
    for slug, members in inputs.items():
        url = f"https://assets.iec.ch/public/tc57/{slug}.zip"
        zipped = work / (slug + ".zip")
        fetch(url, zipped)
        if slug == profile:
            require(url == origin["origin"] and digest(zipped) == origin["zip_sha256"], "NSD schema source changed")
        (work / slug).mkdir()
        with ZipFile(zipped) as archive:
            for name in members:
                member, = [i for i in archive.infolist() if Path(i.filename).name == name]
                require(0 < member.file_size < 8 * 1024 * 1024, "Invalid NSD component size")
                output = work / slug / name
                output.write_bytes(archive.read(member))
                sources[name] = digest(output)
    return sources


def write_probe(work):
    command = ["cargo", "test", "--locked", "--offline", "--release", "-p", "ng-gateway-bin",
               "--test", "opcua_write_probe", "--no-run", "-j", "2", "--message-format=json-render-diagnostics"]
    status, events = run_recorded(command, work / "probe", timeout=3600)
    require(status == 0, "The live OPC UA write client did not compile")
    status, metadata = run_recorded(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                                    work / "metadata")
    require(status == 0, "Missing locked OPC UA test ownership")
    selected, = evaluate("cargo_targets", metadata=str(metadata), events=str(events), target=str(TARGET),
                         outputs=str(TARGET), keys=[["ng-gateway-bin", "opcua_write_probe"]], all_features=False)
    return selected["artifact"]


def protocol_runtime(python):
    """Check the interpreter used by the UI before building or starting any live peer."""
    requirements = Path(__file__).with_name("requirements.txt")
    script = ROOT / "ng-gateway-protocols/iec61850/tests/fixtures/run_named_type_proxy.py"
    versions = subprocess.check_output(
        [python, "-I", "-B", "-c",
         "from importlib.metadata import version; import asyncua, pyasn1; "
         "from pyasn1.codec.ber import decoder, encoder; print(version('asyncua'), version('pyasn1'))"],
        text=True, stderr=subprocess.STDOUT, timeout=60,
    ).strip().splitlines()[-1].split()
    observed = dict(zip(("asyncua", "pyasn1"), versions, strict=True))
    pins = requirements.read_text().splitlines()
    require(all(f"{key}=={value}" in pins for key, value in observed.items()),
            "The installed OPC UA or MMS client differs from the pinned peer environment")
    subprocess.run([python, "-B", script, "--help"], stdout=subprocess.DEVNULL, check=True, timeout=30)
    return {"versions": observed, "interpreter_sha256": digest(Path(python).resolve(strict=True)),
            "requirements_sha256": digest(requirements), "proxy_sha256": digest(script)}


def exercise(work):
    checkout = evaluate("checkout")
    host = Path(subprocess.check_output([os.environ["NG_GATEWAY_VERIFIER"], "cohort-dir", "--profile", "release"],
                                        text=True, timeout=60).strip()).resolve(strict=True)
    cohort = {p.name: digest(p) for p in host.iterdir() if p.is_file()}
    evaluate("cohort", files=cohort)
    collection = read_json(ROOT / "ng-gateway-xtask/verification/results/collection-system/current-results.json")
    require(collection["state"] == "PASSED" and collection["checkout"] == checkout
            and collection["external"]["cohort"] == cohort, "Browser needs this checkout's installed system cohort")
    refs = TARGET / "reference-peers"
    python = str(refs / "python/bin/python")
    try:
        runtime = protocol_runtime(python)
    except (OSError, ValueError, subprocess.SubprocessError) as failure:
        raise RuntimeError("Install the independent browser clients with target/reference-peers/python/bin/python "
                           "-m pip install -r ng-gateway-xtask/verification/system/requirements.txt") from failure
    drivers = ROOT / "ng-gateway-southward"
    paths = {"NG_MODBUS_REFERENCE_PEER": refs / "modbus-driver-peer",
             "NG_MC_REFERENCE_PEER": drivers / "mc/tests/fixtures/vendor_peer.py",
             "NG_CJT188_REFERENCE_PEER": drivers / "cjt188/tests/fixtures/manual_peer.py",
             "NG_DLT645_REFERENCE_PEER": drivers / "dlt645/tests/fixtures/manual_peer.py",
             "NG_EIP_REFERENCE_PEER": refs / "cip-counted-peer", "NG_EIP_DIRECT_REFERENCE_PEER": refs / "cip-direct-peer",
             "NG_IEC104_REFERENCE_PEER_BIN": refs / "iec104-reference_peer",
             "NG_IEC104_INTERROGATION_PEER_BIN": refs / "iec104-interrogation_peer",
             "NG_DNP3_REFERENCE_PEER": refs / "opendnp3-peer", "NG_S7_REFERENCE_PEER": refs / "snap7-peer"}
    nsd = namespaces(work)
    env = {**os.environ, **tools_environment(), **{key: str(value) for key, value in paths.items()},
           **logix(work / "logix"), **mms(work / "tls", True), **mms(work / "plain", False),
           "NG_OPCUA_WRITE_PROBE_BIN": write_probe(work), "NG_TEST_NATIVE_ARTIFACT_DIR": str(host),
           "NG_A4_OPCUA_PYTHON": python, "NG_IEC61850_NAMED_TYPE_PYTHON": python,
           "NG_TIME_OPCUA_PYTHON": python, "NG_TIME_BROKER_PYTHON": python,
           "NG_IEC61850_NSD_COMPONENT_DIR": str(work)}
    peers = {name: digest(Path(path)) for name, path in env.items() if name.startswith("NG_")
             and ("PEER" in name or "PROBE" in name or name.endswith("REFERENCE_MANIFEST")) and Path(path).is_file()}
    started = datetime.now(UTC).isoformat()
    with kafka_peer(restartable=True) as (kafka, bootstrap, _), pulsar_peer() as (pulsar, url):
        env.update(NG_TIME_KAFKA_CONTAINER=kafka, NG_TIME_KAFKA_BOOTSTRAP=bootstrap,
                   NG_TIME_PULSAR_CONTAINER=pulsar, NG_TIME_PULSAR_URL=url)
        terminal, proof, report = run_playwright(env, expected=90, timeout=3000)
    require(evaluate("checkout") == checkout and cohort == {p.name: digest(p) for p in host.iterdir() if p.is_file()}
            and all(digest(Path(env[key])) == value for key, value in peers.items()), "Browser inputs changed")
    files = sorted({row["file"] for row in report["suites"]})
    require(len(files) == 37, "Incomplete browser execution")
    retain_summary(ROOT / "ng-gateway-xtask/verification/results/browser", {
        "scope": "gateway_browser", "command": terminal["argv"], "exit_code": terminal["exit_code"], "started": started,
        "checkout": checkout, "cohort": cohort, "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
        "ui_tree": env["NG_UI_ARTIFACT_TREE"], "peers": peers, "namespaces": nsd, "toolchain": toolchain(),
        "files": files, "stats": report["stats"], "protocol_runtime": runtime, **proof,
    }, stem="results")


if __name__ == "__main__":
    try:
        with TemporaryDirectory(prefix="gateway-browser-") as scratch:
            exercise(Path(scratch).resolve())
    except (OSError, KeyError, RuntimeError, ValueError, subprocess.SubprocessError) as failure:
        facts = (failure.summary if isinstance(failure, BrowserFailure) else
                 {"state": "FAILED", "exit_code": 1, "diagnostic": type(failure).__name__})
        if isinstance(failure, RuntimeError) and str(failure).startswith("Install the independent browser clients"):
            facts["diagnostic"] = str(failure)
        retain_summary(ROOT / "ng-gateway-xtask/verification/results/browser", {
            "scope": "gateway_browser", "coverage": "incomplete", "checkout": evaluate("checkout"),
            "cargo_lock_sha256": digest(ROOT / "Cargo.lock"), "toolchain": toolchain(), **facts,
        }, stem="results")
        raise
