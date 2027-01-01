"""Build the independent VirtualMelsecR fixture with its two native modules."""

import json
from pathlib import Path
import platform
import shutil
import sys
import sysconfig
import tarfile
import zipfile

from common import FIXTURES, LOCKS, ROOT, fetch, run, sha256, verify

DIRECTIVES = "boundscheck=False,wraparound=False,cdivision=True,initializedcheck=False"


def build(name: str, config: dict, work: Path, out: Path) -> None:
    """Install only the locked Python files and Cython extensions in a private venv."""
    lock = LOCKS / "melsec.json"
    verify(lock, config["lock_sha256"])
    pin = json.loads(lock.read_text())
    if pin["commit"] != config["commit"] or pin["role"] != "melsec":
        raise ValueError(f"{name}: unexpected VirtualMelsecR source")
    if sys.implementation.name != "cpython" or platform.python_version() != pin["python"]:
        raise RuntimeError(f"{name} requires CPython {pin['python']} ({pin['abi']})")

    for item in (pin["archive"], pin["cython"]):
        path = work / item["name"]
        fetch(item["url"], item["sha256"], path)
        if path.stat().st_size != item["bytes"]:
            raise ValueError(f"{name}: wrong size for {path.name}")

    # Never execute the upstream setup script or import the translator at runtime.
    source = work / f"VirtualMelsecR-{pin['commit']}"
    (source / "virtualmelsecr").mkdir(parents=True)
    with tarfile.open(work / pin["archive"]["name"], "r:gz") as archive:
        for member, digest in pin["members"].items():
            info = archive.getmember(f"{source.name}/{member}")
            if not info.isfile():
                raise ValueError(f"Expected regular file {member}")
            with archive.extractfile(info) as src, (source / member).open("xb") as dst:
                shutil.copyfileobj(src, dst)
            verify(source / member, digest)
    compiler = work / "compiler"
    with zipfile.ZipFile(work / pin["cython"]["name"]) as wheel:
        for member in wheel.namelist():
            if member.startswith("Cython/") or member == "cython.py":
                wheel.extract(member, compiler)

    venv = out / "venv"
    run([sys.executable, "-I", "-B", "-m", "venv", "--without-pip", venv], work)
    site = venv / "lib" / f"python{sysconfig.get_python_version()}" / "site-packages"
    package = site / "virtualmelsecr"
    package.mkdir()
    for module in (source / "virtualmelsecr").glob("*.py"):
        shutil.copyfile(module, package / module.name)
        verify(package / module.name, pin["members"][f"virtualmelsecr/{module.name}"])
    linker = ["-bundle", "-undefined", "dynamic_lookup"] if sys.platform == "darwin" else ["-shared"]
    for stem in ("memory", "_protocol_fast"):
        src = source / "virtualmelsecr" / f"{stem}.pyx"
        generated = work / f"{stem}.c"
        extension = package / (stem + sysconfig.get_config_var("EXT_SUFFIX"))
        run([sys.executable, "-I", "-B", compiler / "cython.py", "-3", "-X", DIRECTIVES,
             "-o", generated, src], work)
        run(["cc", "-O3", "-Wno-unused-function", "-fPIC", *linker,
             "-I", sysconfig.get_path("include"), generated, "-o", extension], work)

    entry = venv / "bin/python"
    script = out / "vendor_peer.py"
    shutil.copyfile(FIXTURES / "mc/vendor_peer.py", script)
    shutil.copyfile(source / "LICENSE", out / "LICENSE")
    run([entry, "-I", "-B", "-c",
         "import sys, virtualmelsecr as vm, virtualmelsecr.memory, virtualmelsecr._protocol_fast; "
         "sys.exit(vm.__version__ != sys.argv[1])", pin["version"]], work)
    # Rust's ScriptPeer checks the absolute crate fixture path before spawning.
    original = ROOT.parent.parent / "ng-gateway-southward/mc/tests/fixtures/vendor_peer.py"
    if original.is_file():
        verify(original, sha256(script))
        script = original
    binding = {"entry": str(entry), "baseSha256": sha256(entry),
               "script": str(script), "scriptSha256": sha256(script)}
    (out / "bindings.json").write_text(json.dumps({"mc": binding}, indent=2) + "\n")
