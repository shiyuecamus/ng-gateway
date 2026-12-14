"""Compile canonical and retired paths against each actual Cargo Release library."""

import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from build_receipt import build_events
from evidence import ROOT, digest, require, unique_object

APIS = {
    "ng_gateway_app": (
        "application::{Application, ApplicationExit}",
        {"application::ShutdownReport": {"E0603"}},
    ),
    "ng_gateway_common": (
        "permission::NGPermChecker",
        {"NGAppContext": {"E0432"}, "Application": {"E0432"}},
    ),
    "ng_gateway_core": ("northward::manager::NGNorthwardManager", {"realtime::NGRealtimeMonitorHub": {"E0432"}}),
    "ng_gateway_domain": (
        "{error::{auth::AuthError, storage::StorageError}, "
        "ports::{app::AppConfigurationStore, capability::Capabilities, channel_activation::ChannelActivationStore, "
        "driver_registration::DriverArtifactReader, engineering::Engineering, "
        "topology::{DeviceRead, PointRead, TopologyReader}}}",
        {"DbManager": {"E0432"}, "Gateway": {"E0432"}, "entities": {"E0432"},
         "RealtimeMonitorHub": {"E0432"}, "entities::NGEntity": {"E0432"}, "entities::user": {"E0432"},
         "entities::app": {"E0432"},
         "entities::relation": {"E0432"}, "domain::relation": {"E0432"},
         "domain::capability::Capabilities": {"E0432"},
         "domain::capability::ObservationPublication": {"E0432"},
         "domain::engineering::Engineering": {"E0432"},
         "domain::engineering_publication::EngineeringPublication": {"E0432"},
         "domain::resource_quota::QuotaPublicationGrant": {"E0432"},
         "domain::auth::LoginRequest": {"E0432"},
         "domain::control_request::ControlIdentityQuery": {"E0432"}, "domain::credentials": {"E0432"},
         "entities::credentials": {"E0432"}, "enums::credentials": {"E0432"},
         "enums::relation::RelationType": {"E0432"}},
    ),
    "ng_gateway_models": ("lifecycle::ShutdownReport", {}),
    "ng_gateway_repository": (
        "installation::SqliteRepository",
        {"get_db_connection": {"E0432"}, "channel::ChannelRepository": {"E0432", "E0603"},
         "app::AppRepository": {"E0603"}, "app_configuration::AppConfigurationRepository": {"E0432"},
         "channel_configuration::ChannelConfigurationRepository": {"E0603"},
         "control_authority::ControlAuthorityRepository": {"E0603"},
         "device::DeviceRepository": {"E0603"}, "driver::DriverRepository": {"E0603"},
         "persistence::channel::Entity": {"E0603"}, "point::PointRepository": {"E0603"}},
    ),
    "ng_gateway_sdk": (
        "{northward::PluginFactory, southward::RuntimeDevice}",
        {"export": {"E0432"}},
    ),
    "ng_gateway_contracts": (
        "management::{control::{ControlCancelRequest, ControlDetailRequest, ControlReconcileRequest}, "
        "identity::{AuthLoginRequest, AuthPasswordView, AuthTicketView}}", {},
    ),
}
RETIRED_CONSTRUCTORS = {
    "ng_gateway_common": ("permission::NGPermChecker",),
    "ng_gateway_core": ("observer::CoreObserverFactory", "southward::index::RuntimeIndex"),
    "ng_gateway_sdk": ("mqtt::router::MessageRouter", "supervision::handle::HandleCell::<()>"),
}
DRIVER_METHODS = {
    "driver::DriverRepository::read_by_id": "read_by_id",
    "driver::DriverRepository::delete": "delete::<()>",
}


def selected_release_libraries(events, target):
    """Require each actual release unit, including separate Cargo panic modes."""
    libraries = {name: set() for name in APIS}
    for row in build_events(events):
        if row.get("reason") != "compiler-artifact" or row["profile"]["test"]:
            continue
        crate = row["target"]["name"]
        if crate not in libraries or row["target"]["kind"] != ["lib"]:
            continue
        require(Path(row["manifest_path"]) == ROOT / crate.replace("_", "-") / "Cargo.toml",
                f"Wrong Cargo package for {crate}")
        libraries[crate].update(Path(name) for name in row["filenames"] if name.endswith(".rlib"))
    require(all(libraries.values()), "Shared Release omits a required library")
    for paths in libraries.values():
        require(all(path.parent == target / "release" / "deps"
                    and path.resolve(strict=True) == path for path in paths),
                "Cargo library escaped the shared Release target")
    return libraries


def compile_paths(events, target):
    """Run outside the Cargo consumer graph and verify exact compiler outcomes."""
    libraries = selected_release_libraries(events, target)
    before = {path: digest(path) for paths in libraries.values() for path in paths}
    cases = []
    with TemporaryDirectory(prefix="retired-rust-paths-", dir=target) as temporary:
        folder = Path(temporary)
        common = ["rustc", "--edition=2024", "--crate-type=lib", "--emit=metadata",
                  "--error-format=json", "-L", f"dependency={target / 'release' / 'deps'}",
                  "-C", "panic=abort", "-C", "lto=fat"]
        for crate, (canonical, retired) in APIS.items():
            probes = [(path, f"pub use {crate}::{path};\n", expected)
                      for path, expected in [(canonical, set()), *retired.items()]]
            for owner in RETIRED_CONSTRUCTORS.get(crate, ()):
                path = owner + "::new"
                probes.append((path, f"pub fn probe() {{ let _ = {crate}::{path}; }}\n", {"E0599"}))
            if crate == "ng_gateway_repository":
                probes.extend((path, f"pub fn probe() {{ let _ = {crate}::driver::DriverRepository::{method}; }}\n",
                               {"E0603", "E0624"}) for path, method in DRIVER_METHODS.items())
                for method, expected in (("get_connection", "E0599"), ("init", "E0599"),
                                         ("connection", "E0624"), ("startup_drivers", "E0599")):
                    path = f"installation::SqliteRepository::{method}"
                    probes.append((path, f"pub fn probe() {{ let _ = {crate}::{path}; }}\n", {expected}))
            if crate == "ng_gateway_domain":
                for method in ("domain::app::ChangeAppStatus::into_active_model",
                               "domain::configuration::ConfigurationState::iden_values",
                               "enums::common::EntityType::iden_values"):
                    probes.append((method, f"pub fn probe() {{ let _ = {crate}::{method}; }}\n", {"E0599"}))
                for enum_path, variant in (("storage::StorageError", "DBError"),
                                           ("auth::AuthError", "Storage")):
                    path = f"{crate}::error::{enum_path}"
                    probes.append((
                        f"error::{enum_path}::{variant}::sql_err",
                        f"use {path} as Storage;\n"
                        f"pub fn probe(error: &Storage) {{ if let Storage::{variant}(cause) = error {{ "
                        "let _ = cause.sql_err(); } }\n",
                        {"E0599"},
                    ))
            if crate == "ng_gateway_core":
                method = "northward::manager::NGNorthwardManager::create_and_start_app"
                probes.append((method, f"pub fn probe() {{ let _ = {crate}::{method}; }}\n", {"E0599"}))
            for artifact in sorted(libraries[crate]):
                for path, source_code, expected in probes:
                    source = folder / f"consumer_{len(cases)}.rs"
                    source.write_text(source_code)
                    output = source.with_suffix(".rmeta")
                    command = [*common, "--extern", f"{crate}={artifact}", str(source), "-o", str(output)]
                    terminal = subprocess.run(command, cwd=ROOT, capture_output=True, check=False, timeout=40)
                    diagnostics = [json.loads(line, object_pairs_hook=unique_object)
                                   for line in terminal.stderr.splitlines()]
                    errors = [row for row in diagnostics if row.get("level") == "error"
                              and not row["message"].startswith("aborting due to ")]
                    require(all(row.get("code") and any(span["is_primary"] and span["file_name"] == str(source)
                                                        for span in row["spans"]) for row in errors),
                            f"Compiler rejected an unrelated input while checking {crate}::{path}")
                    observed = {row["code"]["code"] for row in errors}
                    require(observed == expected and terminal.returncode == (1 if expected else 0)
                            and output.is_file() == (not expected),
                            f"Unexpected retired-path outcome for {crate}::{path}: "
                            f"exit {terminal.returncode}, {sorted(observed)}")
                    cases.append({"path": f"{crate}::{path}", "library_sha256": before[artifact],
                                  "source_sha256": digest(source), "exit_code": terminal.returncode,
                                  "diagnostics": sorted(observed)})
    require(all(digest(path) == sha for path, sha in before.items()),
            "Release libraries changed during the external compile")
    return {"cargo_events_sha256": digest(events), "cases": cases}
