"""Verify native installation ownership with a real Gateway, SQLite lock, disconnect and restart."""
import argparse
from contextlib import closing
from hashlib import file_digest
from http import HTTPStatus
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import select
import signal
import socket
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
import time
from uuid import UUID, uuid4


def checksum(path):
    with path.open("rb") as source:
        return file_digest(source, "sha256").hexdigest()


def until(check, seconds, detail):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.03)
    raise RuntimeError(detail)


def authorization_storage_case(database, request):
    """Read malformed stored policy text while keeping authentication and the installation catalogue intact."""
    route = "/system/resource-quotas"
    before, ready = request("GET", route)
    assert before == 200 and "nativeLibraries" in ready["data"]
    original = database.stat()
    catalogue_query = "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name"
    revision_query = "SELECT revision FROM auth_policy_state WHERE id=1"
    with closing(sqlite3.connect(database, timeout=5)) as writer:
        with writer:
            writer.execute("BEGIN IMMEDIATE")
            catalogue = writer.execute(catalogue_query).fetchall()
            previous_revision, = writer.execute(revision_query).fetchone()
            row_id, original_text = writer.execute(
                "SELECT p.id,p.v1 FROM casbin p JOIN role r ON r.code=p.v0 "
                "WHERE r.status=0 AND typeof(p.v1)='text' ORDER BY p.id LIMIT 1"
            ).fetchone()
            writer.execute("UPDATE casbin SET v1=CAST(? AS TEXT) WHERE id=?", (b"\xff", row_id))
            revision, = writer.execute(revision_query).fetchone()
            assert revision > previous_revision
        try:
            with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True, timeout=5)) as reader:
                assert reader.execute("SELECT typeof(v1),hex(v1) FROM casbin WHERE id=?", (row_id,)).fetchone() == (
                    "text", "FF",
                )
                try:
                    reader.execute("SELECT v1 FROM casbin WHERE id=?", (row_id,)).fetchone()
                except sqlite3.OperationalError as error:
                    assert "Could not decode to UTF-8" in str(error)
                    sqlite_error = "invalid_policy_text"
                else:
                    raise RuntimeError("The independent SQLite reader decoded malformed policy text")
            identity_status, identity = request("GET", "/user/userinfo")
            assert identity_status == 200 and identity["code"] == 0
            fault, response = request("GET", route)
            assert fault == 503 and response == {"error": "Service Unavailable", "message": "ServiceUnavailable"}
        finally:
            with writer:
                writer.execute("UPDATE casbin SET v1=? WHERE id=?", (original_text, row_id))
                restored_revision, = writer.execute(revision_query).fetchone()
                assert restored_revision > revision and writer.execute(catalogue_query).fetchall() == catalogue
    recovered, ready = request("GET", route)
    assert recovered == 200 and "nativeLibraries" in ready["data"]
    installed = database.stat()
    assert (installed.st_dev, installed.st_ino) == (original.st_dev, original.st_ino)
    return {"case": "installed-authorization-storage-recovers", "policy_revision": revision,
            "restored_policy_revision": restored_revision, "same_catalogue": True,
            "before_http": before, "identity_during_fault_http": identity_status, "failure_http": fault,
            "sqlite_error": sqlite_error, "restored_http": recovered,
            "database_device": installed.st_dev, "database_inode": installed.st_ino}


def exercise(work, host, images, *, managed_mib=None):
    with closing(socket.socket()) as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    config = work / "gateway.toml"
    runtime = (f'[general.runtime]\nmanaged_bytes={managed_mib * 1024 * 1024}\n'
               'storage_bytes=67108864\nworker_threads=4\nmax_blocking_threads=8\ncpu_threads=2\n'
               'max_plugin_runtimes=1\nplugin_worker_threads=1\nplugin_max_blocking_threads=2\n'
               '[general.native_libraries]\nmax_concurrent_loads=2\n') if managed_mib is not None else ''
    web_workers = 'workers=2\nworker_max_blocking_threads=2\n' if managed_mib is not None else ''
    templates = (
        '[web.template_import]\nmax_jobs=1\ncapacity_bytes=16777216\nmax_export_bytes=2097152\n'
        '[web.template_import.limits]\nmax_file_bytes=4194304\nmax_expanded_bytes=16777216\n'
        'max_entry_bytes=8388608\nmax_xml_token_bytes=262144\nmax_rows=1024\nmax_columns=64\n'
        'max_cells=20000\nmax_cell_data_bytes=1048576\nmax_mapped_bytes=2097152\n'
        'max_shared_string_bytes=262144\nmax_style_bytes=131072\nmax_xml_nodes=60000\n'
    ) if managed_mib == 64 else ''
    config.write_text(f'[general]\nruntime_dir={json.dumps(str(work))}\n{runtime}'
                      f'[web]\nhost="127.0.0.1"\nport={port}\n{web_workers}'
                      f'[web.ui]\nenabled=false\n{templates}[db.sqlite]\ntimeout=15000\n')
    db = work / "data/ng-gateway.db"
    env = {key: value for key, value in os.environ.items() if not key.startswith("NG_")}
    auth = {}
    process = None

    def request(method, route, data=None, *, image=None, pause_upload=False):
        headers = {"Origin": f"http://127.0.0.1:{port}", "X-Gateway-Contract": "boot", **auth}
        body = None
        if image:
            boundary = uuid4().hex
            headers["Content-Type"] = f"multipart/form-data; boundary={boundary}"
            body = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{image.name}"\r\n'
                    'Content-Type: application/octet-stream\r\n\r\n').encode() + image.read_bytes() + f"\r\n--{boundary}--\r\n".encode()
        elif data is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(data).encode()
        client = HTTPConnection("127.0.0.1", port, timeout=20)
        try:
            if pause_upload:
                client.putrequest(method, "/api" + route)
                for key, value in headers.items():
                    client.putheader(key, value)
                client.putheader("Content-Length", str(len(body)))
                client.endheaders()
                split = len(body) // 2
                client.send(body[:split])
                return client, body[split:]
            client.request(method, "/api" + route, body=body, headers=headers)
            response = client.getresponse()
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
        finally:
            if not pause_upload:
                client.close()

    def api(method, route, data=None, **kwargs):
        status, response = request(method, route, data, **kwargs)
        if status != 200 or response.get("code") != 0:
            raise RuntimeError(f"{method} {route} returned HTTP {status}, code {response.get('code')}")
        return response["data"]

    def start(log):
        nonlocal process
        process = subprocess.Popen([host, "--config", config], cwd=work, env=env, stdout=log, stderr=log)
        def ready():
            if process.poll() is not None:
                raise RuntimeError(f"Owned Gateway exited {process.returncode}")
            try:
                return request("GET", "/user/userinfo")[0] == 401
            except (OSError, ValueError):
                return False
        until(ready, 40, "Owned Gateway did not accept unauthenticated HTTP")

    def stop():
        nonlocal process
        if process is None:
            return
        try:
            process.send_signal(signal.SIGTERM)
            if process.wait(timeout=65) != 0:
                raise RuntimeError(f"Owned Gateway exited {process.returncode}")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=10)
            process = None

    def login(password):
        return api("POST", "/auth/login", {"username": "system_admin", "password": password,
                                           "request_id": str(uuid4())})["token"]

    def restart(log, password):
        stop()
        auth.clear()
        start(log)
        auth["Authorization"] = "Bearer " + login(password)

    def row(role, digest):
        with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as reader:
            records = reader.execute(f"SELECT id,path,checksum FROM {role} WHERE checksum=? AND source=1",
                                     (digest,)).fetchall()
        if len(records) > 1:
            raise RuntimeError("One installation produced duplicate committed records")
        return records[0] if records else None

    def published(folder):
        paths = []
        for path in folder.glob("*"):
            try:
                UUID(path.stem)
            except ValueError:
                continue
            paths.append(path)
        return paths

    def submitted_marker(folder):
        for marker in (folder / ".ng-gateway-install").glob("*.json"):
            try:
                contents = json.loads(marker.read_bytes())
            except FileNotFoundError:
                continue
            if contents["phase"] == "submitting":
                return marker, contents
        return None

    def quota_sample():
        with closing(HTTPConnection("127.0.0.1", port, timeout=10)) as probe:
            probe.request("GET", "/metrics")
            scraped = probe.getresponse()
            assert scraped.status == 200
            exposition = scraped.read()
            assert b"process_memory_rss_bytes" in exposition
        quota = api("GET", "/system/resource-quotas")
        lifecycle = api("GET", "/system/lifecycle")
        assert lifecycle["management_ready"] and lifecycle["persistence_ready"]
        assert int(lifecycle["managed_bytes_limit"]) == managed_mib * 1024 * 1024
        assert 0 < int(lifecycle["managed_bytes_used"]) <= int(lifecycle["managed_bytes_limit"])
        assert 0 < int(lifecycle["runtime_bytes_used"]) <= int(lifecycle["runtime_bytes_limit"])
        return {"lifecycle": lifecycle, "native": quota["nativeLibraries"],
                "http": quota["httpIngress"], "rss": quota["processRss"]}

    def upload_sizes(role):
        sizes = []
        for path in (work / f"{role}s/custom").glob(f"ng-{role}-*"):
            try:
                sizes.append(path.stat().st_size)
            except FileNotFoundError:
                # Upload retirement may unlink the spool between enumeration and stat.
                continue
        return sizes

    def exercise_runtime_retention(log, password):
        ordered = images if managed_mib == 64 else reversed(images)
        (old_role, old_image), (next_role, next_image) = ordered
        old_digest, next_digest = checksum(old_image), checksum(next_image)
        initial = until(lambda: sample if (sample := quota_sample())["rss"] else None,
                        12, "Missing whole-process RSS measurement")
        assert int(initial["rss"]["bytes"]) > 0
        assert int(initial["native"]["runtimes"]["used"]) == 0
        assert int(initial["native"]["runtimes"]["limit"]) == 1
        assert initial["native"]["pluginWorkerThreads"] == 1
        assert initial["native"]["pluginMaxBlockingThreads"] == 2
        assert api("POST", f"/{old_role}/install", image=old_image) is True
        old = row(old_role, old_digest)
        assert old is not None
        old_artifact = work / old[1]
        assert checksum(old_artifact) == old_digest
        assert api("DELETE", f"/{old_role}/{old[0]}") is True
        assert row(old_role, old_digest) is None and not old_artifact.exists()
        retained = quota_sample()
        assert int(retained["native"]["runtimes"]["used"]) == 1
        assert int(retained["native"]["images"]["used"]) == 1
        assert int(retained["native"]["bytes"]["used"]) == old_image.stat().st_size

        pending_old, _ = request("POST", f"/{old_role}/install", image=old_image, pause_upload=True)
        with closing(pending_old):
            pending_new, remainder = request("POST", f"/{next_role}/install", image=next_image, pause_upload=True)
            with closing(pending_new):
                def overlapping_uploads():
                    progress = {role: sum(upload_sizes(role)) for role, _ in images}
                    return progress if all(progress.values()) else None
                simultaneous = until(overlapping_uploads, 10, "Both multipart spools must have live bytes")
                overlap = quota_sample()
                assert int(overlap["http"]["requests"]["used"]) >= 2
                assert int(overlap["native"]["runtimes"]["used"]) == 1
                assert row(next_role, next_digest) is None
                pending_new.send(remainder)
                response = pending_new.getresponse()
                refusal = {"status": response.status, "body": json.loads(response.read())}
                (work / "capacity-refusal.json").write_text(json.dumps(refusal, indent=2) + "\n")
                assert refusal["status"] == HTTPStatus.SERVICE_UNAVAILABLE, refusal
                assert refusal["body"]["error"] == "Service Unavailable", refusal
                assert "plugin runtime slots are bound; restart" in refusal["body"]["message"], refusal
        until(lambda: not any(upload_sizes(role) for role, _ in images), 10,
              "A finished multipart upload still owns a spool")
        assert row(old_role, old_digest) is None
        registered = row(next_role, next_digest)
        assert registered is not None and checksum(work / registered[1]) == next_digest
        blocked = quota_sample()
        assert int(blocked["native"]["runtimes"]["used"]) == 1
        assert int(blocked["native"]["images"]["used"]) == 2
        assert int(blocked["native"]["refusedRuntimes"]) == int(retained["native"]["refusedRuntimes"]) + 1
        installation = db.stat()
        restart(log, password)
        assert (db.stat().st_dev, db.stat().st_ino) == (installation.st_dev, installation.st_ino)
        reopened = quota_sample()
        assert reopened["lifecycle"]["run_id"] != blocked["lifecycle"]["run_id"]
        assert reopened["lifecycle"]["previous_run"]["run_id"] == blocked["lifecycle"]["run_id"]
        assert reopened["lifecycle"]["previous_run"]["outcome"] == "clean"
        assert row(next_role, next_digest) == registered
        assert int(reopened["native"]["runtimes"]["used"]) == 1
        assert int(reopened["native"]["images"]["used"]) == 1
        assert int(reopened["native"]["bytes"]["used"]) == next_image.stat().st_size
        assert int(reopened["native"]["refusedRuntimes"]) == 0
        stop()
        return {"managed_mib": managed_mib, "profiles_exited_cleanly": 2,
                "database_device": installation.st_dev, "database_inode": installation.st_ino,
                "configuration_sha256": checksum(config), "old_image": old_digest, "next_image": next_digest,
                "old_role": old_role, "next_role": next_role,
                "initial": initial, "after_driver_uninstall": retained, "overlap": overlap,
                "pending_upload_bytes": simultaneous, "capacity_refusal": refusal,
                "before_restart": blocked, "after_restart": reopened}

    observed = {}
    password = f"Disposable Gateway test {uuid4()}"
    with (work / "host.log").open("xb") as log:
        try:
            subprocess.run([host, "--init-empty", "--config", config], cwd=work, env=env,
                           stdout=log, stderr=log, check=True, timeout=60)
            start(log)
            seed = json.loads((work / "data/ng-gateway.db.identity/bootstrap-admin.json").read_bytes())["password"]
            auth["Authorization"] = "Bearer " + login(seed)
            api("PUT", "/auth/password", {"old_password": seed, "new_password": password})
            auth["Authorization"] = "Bearer " + login(password)
            if managed_mib is not None:
                return exercise_runtime_retention(log, password)
            authorization_storage = authorization_storage_case(db, request)
            for role, image in images:
                digest = checksum(image)
                folder = work / f"{role}s/custom"
                with closing(sqlite3.connect(db, isolation_level=None)) as locker:
                    client, rest = request("POST", f"/{role}/install", image=image, pause_upload=True)
                    try:
                        # Auth/session work has passed when the actual upload owner creates its temporary file.
                        until(lambda: any(folder.iterdir()), 10, f"The {role} upload never started")
                        # Reserve the writer while allowing catalogue preflight reads.
                        # A shared reader would let a background writer enter PENDING and block preflight too.
                        locker.execute("BEGIN IMMEDIATE")
                        assert locker.execute(f"SELECT count(*) FROM {role} WHERE checksum=?", (digest,)).fetchone() == (0,)
                        client.send(rest)
                        def before_commit():
                            if submitted := submitted_marker(folder):
                                _, contents = submitted
                                path = folder / contents["target"]
                                assert published(folder) == [path] and contents["digest"] == digest
                                return path
                            if select.select([client.sock], [], [], 0)[0]:
                                result = client.getresponse()
                                raise RuntimeError(f"{role} responded before publication: HTTP {result.status} "
                                                   f"{result.read(512).decode(errors='replace')}")
                            return None
                        path = until(before_commit, 10, f"Missing published {role} before commit, directory={folder.is_dir()}")
                        assert locker.execute(f"SELECT count(*) FROM {role} WHERE checksum=?", (digest,)).fetchone() == (0,)
                    finally:
                        client.close()
                        if locker.in_transaction:
                            locker.execute("ROLLBACK")
                record = until(lambda: row(role, digest), 15, f"Disconnected {role} registration did not commit")
                assert (work / record[1]).resolve() == path and checksum(path) == digest
                expected_slots = len(observed) + 1
                until(lambda: int(api("GET", "/system/resource-quotas")["nativeLibraries"]["runtimes"]["used"])
                      == expected_slots, 15, "Native activation did not outlive the disconnected client")
                duplicate, _ = request("POST", f"/{role}/install", image=image)
                assert duplicate == 409 and published(folder) == [path], f"duplicate HTTP {duplicate}, artifacts {published(folder)}"
                assert not list((folder / ".ng-gateway-install").glob("*.json")), "confirmed artifact still has an outstanding intent"
                observed[role] = {"id": record[0], "path": record[1], "sha256": digest, "duplicate_http": duplicate}
            restart(log, password)
            for role, previous in observed.items():
                assert row(role, previous["sha256"]) == (previous["id"], previous["path"], previous["sha256"])
                assert api("DELETE", f"/{role}/{previous['id']}") is True
                assert row(role, previous["sha256"]) is None and not (work / previous["path"]).exists()
                previous["reopened_and_removed"] = True
            # Terminate a separate run after publication and durable submission, before SQLite can commit.
            restart(log, password)
            role, image = images[0]
            folder = work / f"{role}s/custom"
            client, rest = request("POST", f"/{role}/install", image=image, pause_upload=True)
            try:
                until(lambda: any(path.is_file() for path in folder.iterdir()), 10, "crash-case upload did not start")
                with closing(sqlite3.connect(db, isolation_level=None)) as locker:
                    locker.execute("BEGIN IMMEDIATE")
                    assert locker.execute(f"SELECT count(*) FROM {role} WHERE source=1").fetchone() == (0,)
                    client.send(rest)
                    marker, contents = until(lambda: submitted_marker(folder), 10,
                                             "did not reach the durable submission boundary")
                    process.kill()
                    assert process.wait(timeout=10) == -signal.SIGKILL
                    process = None
                    locker.execute("ROLLBACK")
            finally:
                client.close()
            assert row(role, checksum(image)) is None
            restart(log, password)
            assert json.loads(marker.read_bytes()) == contents
            assert checksum(folder / contents["target"]) == contents["digest"] == checksum(image)
            assert row(role, contents["digest"]) is None
            assert int(api("GET", "/system/resource-quotas")["nativeLibraries"]["runtimes"]["used"]) == 0
            observed[role]["interrupted_submission"] = {
                "operation": contents["operation"], "phase": contents["phase"], "digest": contents["digest"],
                "exit_signal": "SIGKILL", "retained_after_restart": True, "reissued": False,
            }
        finally:
            stop()
    return {"registrations": observed, "authorization_storage": authorization_storage}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True, type=Path)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--plugin", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--work-directory", type=Path)
    parser.add_argument("--managed-mib", type=int, choices=(64, 512))
    opts = parser.parse_args()
    host = opts.host.resolve(strict=True)
    images = [(role, src.resolve(strict=True)) for role, src in (("driver", opts.driver), ("plugin", opts.plugin)) if src]
    if opts.managed_mib is not None and len(images) != 2:
        parser.error("--managed-mib requires an actual driver and plugin")
    products = {str(path): checksum(path) for path in [host, *(image for _, image in images)]}
    if opts.work_directory:
        work = opts.work_directory.resolve()
        work.mkdir(mode=0o700)
        result = exercise(work, host, images, managed_mib=opts.managed_mib)
    else:
        with TemporaryDirectory(prefix="native-registration-lifecycle-") as directory:
            result = exercise(Path(directory).resolve(), host, images, managed_mib=opts.managed_mib)
    assert all(checksum(Path(path)) == value for path, value in products.items())
    if opts.managed_mib is not None:
        result = {"runtime_admission": result}
    opts.output.write_text(json.dumps({"products": products, **result}, indent=2) + "\n")
