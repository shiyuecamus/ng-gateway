//! Admitted interface DTO construction while native snapshot bytes remain borrowed.

use super::{
    classify_interface, received_formatted, received_text, should_skip_interface,
    snapshot::{Address, Interface},
    MacosServiceInfo,
};
use ng_gateway_domain::{
    domain::network::{
        InterfaceKind, IpMethod, Ipv4AddressInfo, Ipv4Config, Ipv6AddressInfo, Ipv6Config,
        LinkState, NetworkInterfaceSummary, WifiMode,
    },
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::allocation::Buffer;
use std::{
    collections::{BTreeMap, HashSet},
    io,
    net::IpAddr,
};

#[cfg(test)]
#[path = "../../../../../tests/unit/network/platform/macos/data.rs"]
mod tests;

/// Scratch row storage owns address capacities until the actual DTO receiver accepts them.
struct Row {
    /// Already admitted name/display/MAC fields.
    summary: NetworkInterfaceSummary,
    /// IPv4 backing grows only after replacement-capacity admission.
    ipv4: Buffer<Ipv4AddressInfo>,
    /// IPv6 backing grows only after replacement-capacity admission.
    ipv6: Buffer<Ipv6AddressInfo>,
}

/// A finite index and admitted scratch rows project the existing complete interface DTO.
pub(super) struct InterfaceRows<'a> {
    /// Actual request data scope, retained independently of the HTTP waiter.
    receiving: &'a RequestInput<()>,
    /// Private lookup metadata is bounded by the admitted native interface count.
    index: BTreeMap<u16, Option<usize>>,
    /// Complete scratch row capacity is admitted before any row factory executes.
    rows: Buffer<Row>,
}

impl<'a> InterfaceRows<'a> {
    /// Reserve a complete row ceiling before copying any native interface fields.
    pub(super) fn new(receiving: &'a RequestInput<()>, count: usize) -> NGResult<Self> {
        receiving.check().map_err(NGError::network_admission)?;
        Ok(Self {
            receiving,
            index: BTreeMap::new(),
            rows: Buffer::try_with_capacity(receiving.origin().allocation_budget(), count)
                .map_err(NGError::network_admission)?,
        })
    }

    /// Keep original filtering/classification/native-service precedence and copy fields fallibly.
    pub(super) fn push_interface(
        &mut self,
        interface: Interface<'_>,
        services: &BTreeMap<String, MacosServiceInfo>,
        wifi_names: &HashSet<String>,
    ) -> NGResult<()> {
        self.receiving.check().map_err(NGError::network_admission)?;
        if self.index.contains_key(&interface.index) {
            return Err(NGError::network_admission(
                io::ErrorKind::InvalidData.into(),
            ));
        }
        if should_skip_interface(interface.name) {
            self.index.insert(interface.index, None);
            return Ok(());
        }
        let name = received_text(self.receiving, interface.name)?;
        let display_name = Some(received_text(
            self.receiving,
            services
                .get(interface.name)
                .map_or(interface.name, |service| service.service_name.as_str()),
        )?);
        let kind = classify_interface(interface.name, services, wifi_names);
        let mac_address = interface
            .mac
            .map(|mac| {
                received_formatted(
                    self.receiving,
                    format_args!(
                        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                    ),
                )
            })
            .transpose()?;
        let position = self.rows.len();
        self.rows
            .try_push_with(|| Row {
                summary: NetworkInterfaceSummary {
                    name,
                    display_name,
                    kind,
                    link_state: LinkState::Down,
                    mac_address,
                    ipv4: None,
                    ipv6: None,
                    wifi_mode: (kind == InterfaceKind::Wifi).then_some(WifiMode::Station),
                    connected_ssid: None,
                    ap_ssid: None,
                    signal_dbm: None,
                    signal_quality: None,
                    speed_mbps: None,
                    rx_bytes: None,
                    tx_bytes: None,
                },
                ipv4: Buffer::default(),
                ipv6: Buffer::default(),
            })
            .map_err(NGError::network_admission)?;
        self.index.insert(interface.index, Some(position));
        Ok(())
    }

    /// Preserve all IPv4/IPv6 addresses and original missing-mask defaults before each push.
    pub(super) fn push_address(&mut self, address: Address) -> NGResult<()> {
        self.receiving.check().map_err(NGError::network_admission)?;
        let position = self
            .index
            .get(&address.index)
            .ok_or_else(|| NGError::network_admission(io::ErrorKind::InvalidData.into()))?;
        let Some(position) = *position else {
            return Ok(());
        };
        let row = self
            .rows
            .get_mut(position)
            .ok_or_else(|| NGError::network_admission(io::ErrorKind::InvalidData.into()))?;
        match address.ip {
            IpAddr::V4(ip) => {
                let prefix = match address.netmask {
                    Some(IpAddr::V4(mask)) => u32::from(mask).count_ones() as u8,
                    None => 24,
                    _ => {
                        return Err(NGError::network_admission(
                            io::ErrorKind::InvalidData.into(),
                        ))
                    }
                };
                reserve_entry(self.receiving, &mut row.ipv4)?;
                row.ipv4
                    .try_push_with(|| Ipv4AddressInfo {
                        address: IpAddr::V4(ip),
                        prefix_length: prefix,
                    })
                    .map_err(NGError::network_admission)?;
            }
            IpAddr::V6(ip) => {
                let prefix = match address.netmask {
                    Some(IpAddr::V6(mask)) => u128::from(mask).count_ones() as u8,
                    None => 64,
                    _ => {
                        return Err(NGError::network_admission(
                            io::ErrorKind::InvalidData.into(),
                        ))
                    }
                };
                reserve_entry(self.receiving, &mut row.ipv6)?;
                row.ipv6
                    .try_push_with(|| Ipv6AddressInfo {
                        address: IpAddr::V6(ip),
                        prefix_length: prefix,
                    })
                    .map_err(NGError::network_admission)?;
            }
        }
        row.summary.link_state = LinkState::Up;
        Ok(())
    }

    /// Transfer the same address backing and final row array into the actual receiving receipt.
    pub(super) fn finish(self) -> NGResult<Vec<NetworkInterfaceSummary>> {
        let Self {
            receiving,
            index,
            rows,
        } = self;
        drop(index);
        let mut output =
            Buffer::try_with_capacity(receiving.origin().allocation_budget(), rows.len())
                .map_err(NGError::network_admission)?;
        for Row {
            mut summary,
            ipv4,
            ipv6,
        } in rows
        {
            if !ipv4.is_empty() {
                summary.ipv4 = Some(Ipv4Config {
                    addresses: ipv4
                        .transfer(receiving.storage_credit())
                        .map_err(NGError::network_admission)?,
                    gateway: None,
                    dns: Vec::new(),
                    search_domains: Vec::new(),
                    method: IpMethod::Dhcp,
                });
            }
            if !ipv6.is_empty() {
                summary.ipv6 = Some(Ipv6Config {
                    addresses: ipv6
                        .transfer(receiving.storage_credit())
                        .map_err(NGError::network_admission)?,
                    gateway: None,
                    dns: Vec::new(),
                    method: IpMethod::Dhcp,
                });
            }
            output
                .try_push_with(|| summary)
                .map_err(NGError::network_admission)?;
        }
        // Native BSD names are unique; unstable sorting preserves the order without scratch rows.
        output.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        output
            .transfer(receiving.storage_credit())
            .map_err(NGError::network_admission)
    }
}

/// Every replacement array keeps its old data and quota through fallible growth.
fn reserve_entry<T>(receiving: &RequestInput<()>, values: &mut Buffer<T>) -> NGResult<()> {
    if values.len() == values.capacity() {
        let next = values
            .capacity()
            .checked_mul(2)
            .ok_or_else(|| NGError::network_admission(io::ErrorKind::OutOfMemory.into()))?
            .max(4);
        values
            .try_grow_capacity(receiving.origin().allocation_budget(), next)
            .map_err(NGError::network_admission)?;
    }
    Ok(())
}
