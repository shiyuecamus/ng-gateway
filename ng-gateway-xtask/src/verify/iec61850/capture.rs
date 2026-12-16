//! Capture original MMS exchanges before the Rust consumer classifies live termination frames.
use super::{
    build::Application,
    libtests::Binary,
    matrix::{Edition, Endpoint, Mode, CAPTURE_TEST},
    service::{Environment, Hosts},
};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, RunContext},
    receipts,
    terminal::{self, ExitPolicy},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, net::SocketAddr, path::Path, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Capture {
    Report,
    Unbuffered,
    Reservation,
    UnbufferedReservation,
    EnableGi,
    Control,
}

impl Capture {
    pub(super) const ALL: [Self; 6] = [
        Self::Report,
        Self::Unbuffered,
        Self::Reservation,
        Self::UnbufferedReservation,
        Self::EnableGi,
        Self::Control,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Report => "capture-report",
            Self::Unbuffered => "capture-urcb",
            Self::Reservation => "capture-rcb-lifecycle",
            Self::UnbufferedReservation => "capture-urcb-lifecycle",
            Self::EnableGi => "capture-urcb-enable-gi",
            Self::Control => "capture",
        }
    }

    pub(super) fn service(self) -> Mode {
        match self {
            Self::Control => Mode::Control,
            Self::EnableGi => Mode::NoGi,
            _ => Mode::Report,
        }
    }

    fn budget(self) -> Duration {
        Duration::from_secs(match self {
            Self::Control => 25,
            Self::Report | Self::Unbuffered => 10,
            _ => 12,
        })
    }

    fn check(self, output: &str, diagnostic: &str) -> AnyhowResult<usize> {
        let stages = output
            .lines()
            .filter_map(|line| line.strip_prefix("stage="))
            .collect::<Vec<_>>();
        let mut reports = 0;
        for line in output
            .lines()
            .filter_map(|line| line.strip_prefix("received="))
        {
            let frame = hex::decode(line)?;
            if frame.first() == Some(&0xa3) {
                ensure!(frame.len() > 2, "Short independent report");
                reports += 1;
            }
        }
        ensure!(reports > 0, "No live MMS InformationReport");
        if self == Self::Control {
            ensure!(
                stages
                    == [
                        "model1",
                        "model2",
                        "normal-cancel",
                        "model3",
                        "negative-response",
                        "model4",
                        "negative-termination",
                        "enhanced-cancel"
                    ]
                    && reports == 4
                    && diagnostic
                        .lines()
                        .filter(|s| s.starts_with("captured_terminations="))
                        .eq(["captured_terminations=3"]),
                "Incomplete independent control exchange"
            );
        } else {
            let mut expected = vec!["rcb_attributes", "rcb_read"];
            if !matches!(self, Self::Report | Self::Unbuffered) {
                expected.push("rcb_reservation_read");
                if self == Self::EnableGi {
                    expected.extend(["rcb_trigger_write", "rcb_trigger_read"]);
                }
                if self == Self::Reservation {
                    if stages.contains(&"rcb_anchor_write") {
                        expected.push("rcb_anchor_write");
                    }
                    expected.push("rcb_anchor_read");
                }
                expected.extend(["rcb_enable_write", "rcb_enabled_read"]);
            }
            ensure!(
                stages == expected
                    && ["reserve_rcb_error=0", "enable_rcb_error=0", "gi_error=0"]
                        .into_iter()
                        .all(|stage| diagnostic.lines().filter(|&line| line == stage).count() == 1),
                "Incorrect MMS lifecycle stages for {self:?}"
            );
        }
        Ok(reports)
    }

    pub(super) fn exercise(
        self,
        root: &Path,
        hosts: &Hosts<'_>,
        edition: Edition,
        consumer: &Binary,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let dir = hosts.dir;
        fs::create_dir(dir)?;
        let control = self == Self::Control;
        let role = if control {
            Application::Control
        } else {
            Application::Mms
        };
        let program = hosts.images.select(role)?;
        let endpoint = Endpoint::new(edition, self.service(), "CAPTURE_ADDR");
        let (observed,servers)=hosts.serve(run,&[endpoint],Environment::new(),|scope,env|{
            let addr:SocketAddr=env.get("NG_IEC61850_CAPTURE_ADDR").context("No live IEC endpoint")?.parse()?;
            ensure!(addr.ip().is_loopback() && addr.port()>0,"Non-loopback capture");
            let mut capture=CommandSpec::new(&program,dir,self.budget())?;
            capture.command().arg(self.name()).arg(addr.port().to_string());
            let status=capture.run(scope,&dir.join("capture"),&[])?;
            let path=dir.join("exchange.json");
            receipts::terminal(&path,&serde_json::to_value(&status)?)?;
            status.require_success()?;
            status.confirmed_exit(Path::new("capture"),ExitPolicy::Command)?;
            let (raw,err)=status.original_logs(&dir.join("capture"))?;
            let reports=self.check(&terminal::log(&raw.path)?,&terminal::log(&err.path)?)?;
            let mut exchange=json!({"phase":self.name(),"edition":edition,"program":role.file(),"reports":reports,"monotonic_ns":status.monotonic_ns,"classification":null,
                "stdout_sha256":raw.sha256,"stderr_sha256":err.sha256,"terminal_sha256":digest(&path)?});
            if control{
                let mut command=consumer.command(root,CAPTURE_TEST,Duration::from_secs(120))?;
                command.command().env("NG_IEC61850_CONTROL_CAPTURE_PATH",&raw.path)
                    .env("NG_IEC61850_PEER_EDITION",edition.label());
                let status=command.run(scope,&dir.join("classification"),&[])?;
                exchange["classification"]=consumer.observed(dir,CAPTURE_TEST,status)?;
            }
            ensure!(digest(&raw.path)?==raw.sha256 && digest(&err.path)?==err.sha256,
                "IEC capture changed before retirement");
            Ok(exchange)
        })?;
        Ok(json!({"capture":observed,"servers":servers}))
    }
}
