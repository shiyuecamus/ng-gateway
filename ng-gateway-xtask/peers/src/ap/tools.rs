//! Only commands reached by the installed AP scripts exist in this private command directory.
use super::{
    Call, Interface, State, Suite, AUTO, AUTO_SCRIPT, CONFIG, DEDICATED, OWNER, SETUP,
    SETUP_SCRIPT, STATION, TEARDOWN_SCRIPT, VIRTUAL,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process::{getppid, kill_process, Signal};
use std::{
    fs,
    io::{self, Write},
    path::{Component, Path},
    process::Command,
    thread,
    time::Duration,
};

pub(super) const NAMES: &[&str] = &[
    "iw",
    "nmcli",
    "ip",
    "systemctl",
    "hostapd",
    "dnsmasq",
    "iptables",
    "sysctl",
    "sleep",
    "mv",
    "stat",
];

impl State {
    fn target(&mut self, name: &str) -> AnyhowResult<()> {
        ensure!(
            matches!(name, STATION | DEDICATED | VIRTUAL),
            "Unregistered AP target"
        );
        self.calls.last_mut().context("No command")?.target = Some(name.to_owned());
        Ok(())
    }

    fn iw(&mut self, args: &[&str]) -> AnyhowResult<u8> {
        match args {
            [] | ["dev"] => {
                for (name, iface) in &self.interfaces {
                    println!("phy#{}\n\tInterface {name}", iface.phy);
                }
            }
            ["phy", label, "info"] => {
                let phy = label
                    .strip_prefix("phy")
                    .context("Unknown radio name")?
                    .parse::<u32>()?;
                let Some(text) = self.radios.get(&phy) else {
                    return Ok(1);
                };
                if self.fault.phy_delay {
                    self.save()?;
                    thread::sleep(Duration::from_secs(30));
                }
                let mut out = io::stdout().lock();
                out.write_all(text.as_bytes())?;
                if self.fault.large_phy && phy == 0 {
                    self.save()?;
                    for _ in 0..256 {
                        out.write_all(&[b'x'; 4096])?;
                    }
                    out.write_all(&[b'x'; 32])?;
                }
            }
            ["dev", name, "info"] => {
                if self.fault.identity && *name == VIRTUAL {
                    return Ok(1);
                }
                let Some(v) = self.interfaces.get(*name) else {
                    return Ok(1);
                };
                println!(
                    "Interface {name}\n\tifindex {}\n\twdev {}\n\taddr {}\n\ttype {}\n\twiphy {}",
                    v.index, v.wdev, v.mac, v.role, v.phy
                );
            }
            ["dev", STATION, "interface", "add", VIRTUAL, "type", "__ap"] => {
                self.target(VIRTUAL)?;
                if self.interfaces.contains_key(VIRTUAL) || self.fault.create_before {
                    return Ok(1);
                }
                let station = self.interfaces.get(STATION).context("No controlled STA")?;
                self.interfaces
                    .insert(VIRTUAL.into(), Interface::virtual_ap(station));
                if self.fault.create_unknown {
                    return Ok(1);
                }
            }
            [method, selector, operation @ ..] if matches!(*method, "dev" | "wdev") => {
                let name = if *method == "dev" {
                    (*selector).to_owned()
                } else {
                    let Some((name, _)) = self
                        .interfaces
                        .iter()
                        .find(|(_, iface)| iface.wdev == *selector)
                    else {
                        return Ok(1);
                    };
                    name.clone()
                };
                self.target(&name)?;
                let Some(iface) = self.interfaces.get_mut(&name) else {
                    return Ok(1);
                };
                match operation {
                    ["del"] => {
                        ensure!(
                            !iface.physical && *method == "wdev",
                            "Attempted unowned or physical interface deletion"
                        );
                        if self.fault.delete {
                            return Ok(if self.suite == Suite::Bootstrap {
                                23
                            } else {
                                1
                            });
                        }
                        self.interfaces.remove(&name);
                    }
                    ["set", "type", "managed"] => {
                        if self.fault.restore {
                            return Ok(1);
                        }
                        iface.role = "managed".into();
                    }
                    ["set", "type", "__ap"] => iface.role = "AP".into(),
                    _ => anyhow::bail!("Unknown iw operation"),
                }
            }
            _ => anyhow::bail!("Unknown iw selection"),
        }
        Ok(0)
    }

    fn ip(&mut self, args: &[&str]) -> AnyhowResult<u8> {
        match args {
            ["route", "show", "default"] => println!("default via 192.0.2.254 dev eth9"),
            ["link", "set", "dev", name, action @ ..] => {
                self.target(name)?;
                let Some(iface) = self.interfaces.get_mut(*name) else {
                    return Ok(1);
                };
                match action {
                    ["address", address] => iface.mac = (*address).to_owned(),
                    ["up"] if self.fault.link_up && *name == VIRTUAL => return Ok(1),
                    ["up"] => iface.up = true,
                    ["down"] => iface.up = false,
                    _ => anyhow::bail!("Unknown link change"),
                }
            }
            ["addr", "flush", "dev", name] => {
                self.target(name)?;
                let Some(iface) = self.interfaces.get_mut(*name) else {
                    return Ok(1);
                };
                iface.address = None;
            }
            ["addr", "add", address, "dev", name] => {
                self.target(name)?;
                let Some(iface) = self.interfaces.get_mut(*name) else {
                    return Ok(1);
                };
                iface.address = Some((*address).to_owned());
            }
            _ => anyhow::bail!("Unknown ip operation"),
        }
        Ok(0)
    }

    fn nmcli(&mut self, args: &[&str]) -> AnyhowResult<u8> {
        match args {
            ["-t", "-f", fields, "device", "status"] => {
                for (name, _) in self.interfaces.iter().filter(|(_, iface)| iface.physical) {
                    let state = if self.suite == Suite::Bootstrap {
                        "connected"
                    } else {
                        "disconnected"
                    };
                    match *fields {
                        "DEVICE,TYPE,STATE" => println!("{name}:wifi:{state}"),
                        "DEVICE,STATE" => println!("{name}:{state}"),
                        _ => anyhow::bail!("Unknown device status fields"),
                    }
                }
            }
            ["device", "disconnect", name] => self.target(name)?,
            ["device", "set", name, "managed", value] => {
                self.target(name)?;
                if self.fault.handoff && *value == "yes" {
                    return Ok(1);
                }
                let Some(iface) = self.interfaces.get_mut(*name) else {
                    return Ok(1);
                };
                iface.managed = match *value {
                    "yes" => true,
                    "no" => false,
                    _ => anyhow::bail!("Unknown NM handoff"),
                };
            }
            _ => anyhow::bail!("Unknown NM command"),
        }
        Ok(0)
    }

    fn systemctl(&mut self, args: &[&str]) -> AnyhowResult<u8> {
        if args == ["daemon-reload"] {
            return Ok(0);
        }
        let (action, unit) = match args {
            [action, unit] | [action, "--quiet" | "--now", unit] => (*action, *unit),
            _ => anyhow::bail!("No service selection"),
        };
        ensure!(
            super::SERVICES.contains(&unit)
                || matches!(unit, AUTO | "dnsmasq.service" | "hostapd.service"),
            "Unknown service"
        );
        match action {
            "is-active" => {
                let enabled = self.active.get(unit).copied().unwrap_or(false);
                if !args.contains(&"--quiet") {
                    println!("{}", if enabled { "active" } else { "inactive" });
                }
                if !enabled {
                    return Ok(3);
                }
            }
            "is-enabled" => {
                let enabled = self.enabled.get(unit).copied().unwrap_or(false);
                println!("{}", if enabled { "enabled" } else { "disabled" });
                if !enabled {
                    return Ok(1);
                }
            }
            "enable" | "disable" | "reenable" => {
                self.enabled.insert(unit.into(), action != "disable");
            }
            "mask" => {}
            "start" | "stop" | "restart" => {
                let starting = action != "stop";
                if starting && self.fault.fail_unit.as_deref() == Some(unit) {
                    return Ok(if self.suite == Suite::Bootstrap {
                        17
                    } else {
                        1
                    });
                }
                let script = match (unit, starting) {
                    (SETUP, false) => Some(TEARDOWN_SCRIPT),
                    (SETUP, true) if !self.active.get(unit).copied().unwrap_or(false) => {
                        Some(SETUP_SCRIPT)
                    }
                    (AUTO, true) => Some(AUTO_SCRIPT),
                    _ => None,
                };
                if let Some(script) = script {
                    self.save()?;
                    let mut command = Command::new("/usr/bin/bash");
                    command
                        .arg(Path::new("scripts/runtime").join(script))
                        .env("RUNTIME_DIRECTORY", OWNER);
                    if self.suite == Suite::Bootstrap {
                        for line in fs::read_to_string(Path::new(CONFIG).join("ap-env"))?.lines() {
                            if line.starts_with('#') {
                                continue;
                            }
                            let Some((key, value)) = line.split_once('=') else {
                                continue;
                            };
                            ensure!(
                                matches!(
                                    key,
                                    "AP_IFACE"
                                        | "STA_IFACE"
                                        | "UPLINK_IFACE"
                                        | "AP_MODE"
                                        | "AP_EXCLUSIVE"
                                        | "AP_IP"
                                        | "AP_PREFIX"
                                        | "AP_DHCP_START"
                                        | "AP_DHCP_END"
                                ),
                                "Unexpected bootstrap field"
                            );
                            command.env(key, value.trim_matches('"'));
                        }
                    }
                    let status = command.status()?;
                    *self = Self::load()?;
                    if !status.success() {
                        return Ok(u8::try_from(
                            status.code().context("AP service was interrupted")?,
                        )?);
                    }
                }
                self.active.insert(unit.to_owned(), starting);
            }
            _ => anyhow::bail!("Unsupported service action"),
        }
        Ok(0)
    }
    fn filesystem(&mut self, tool: &str, args: &[&str]) -> AnyhowResult<u8> {
        let (source, target) = match (tool, args) {
            ("mv", ["--no-clobber", "-T", "--", source, target])
            | ("mv", ["-T", "--", source, target])
            | ("mv", ["--", source, target]) => (*source, *target),
            ("stat", ["-c", "%d:%i", "--", target]) => (*target, *target),
            _ => anyhow::bail!("Unexpected fixture file operation"),
        };
        for name in [source, target] {
            let path = Path::new(name);
            ensure!(
                (path.starts_with(CONFIG) || path.starts_with(OWNER))
                    && path
                        .components()
                        .all(|part| matches!(part, Component::RootDir | Component::Normal(_))),
                "Outside AP fixture files"
            );
        }
        if tool == "stat"
            && target == "/var/lib/ng-gateway/ap/.ap-config.intent"
            && self.fault.intent_stat
        {
            self.fault.intent_stat = false;
            return Ok(21);
        }
        let publish = tool == "mv"
            && target.starts_with(CONFIG)
            && source.contains("/.ap-bootstrap.")
            && !source.contains("/old-");
        if publish && target.ends_with("/hostapd.conf") && self.fault.publish {
            self.fault.publish = false;
            if self.fault.foreign {
                let replaced = Path::new(CONFIG).join("ap-env");
                fs::remove_file(&replaced)?;
                fs::write(replaced, "FOREIGN=preserve\n")?;
            }
            return Ok(19);
        }
        self.save()?;
        let native = if tool == "mv" {
            "/usr/bin/mv"
        } else {
            "/usr/bin/stat"
        };
        let status = Command::new(native).args(args).status()?;
        if !status.success() {
            return Ok(u8::try_from(
                status.code().context("File operation interrupted")?,
            )?);
        }
        if publish && target.ends_with("/ap-env") && self.fault.crash {
            let parent = getppid().context("Missing private script owner")?;
            ensure!(
                parent.as_raw_nonzero().get() > 1
                    && fs::read_link(format!("/proc/{parent}/exe"))?
                        == Path::new("/usr/bin/bash").canonicalize()?,
                "Unrelated namespace parent"
            );
            kill_process(parent, Signal::KILL)?;
        }
        Ok(0)
    }
}

pub(super) fn invoke(tool: &str, args: Vec<String>) -> AnyhowResult<u8> {
    let mut state = State::load()?;
    state.calls.push(Call {
        tool: tool.into(),
        args: args.clone(),
        target: None,
    });
    let argv = args.iter().map(String::as_str).collect::<Vec<_>>();
    let code = match tool {
        "iw" => state.iw(&argv)?,
        "nmcli" => state.nmcli(&argv)?,
        "ip" => state.ip(&argv)?,
        "systemctl" => state.systemctl(&argv)?,
        "mv" | "stat" => state.filesystem(tool, &argv)?,
        "hostapd" | "dnsmasq" | "sysctl" | "sleep" => 0,
        "iptables" => u8::from(argv.contains(&"-C")),
        _ => anyhow::bail!("Unexpected native command"),
    };
    state.save()?;
    Ok(code)
}
