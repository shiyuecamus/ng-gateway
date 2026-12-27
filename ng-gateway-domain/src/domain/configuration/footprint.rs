//! Measure the moved native graph independently of upload buffers and parser reservations.

use super::{ConfigurationChange as C, ConfigurationFootprint};
use crate::{
    domain::{
        action::{NewAction, Parameters},
        device::NewDevice,
        import::ImportedDevicePoints,
        point::NewPoint,
    },
    json_bound::{owned_value_bound, BoundError},
};
use serde_json::Value;

impl ConfigurationFootprint {
    fn add(&mut self, bytes: usize) -> Result<(), BoundError> {
        self.bytes = self.bytes.checked_add(bytes).ok_or(BoundError::Capacity)?;
        Ok(())
    }

    fn vector<T>(&mut self, items: &Vec<T>, maximum: usize) -> Result<(), BoundError> {
        self.work = self
            .work
            .checked_add(items.len())
            .filter(|v| *v <= maximum)
            .ok_or(BoundError::Capacity)?;
        self.add(
            items
                .capacity()
                .checked_mul(size_of::<T>())
                .ok_or(BoundError::Capacity)?,
        )
    }

    fn json(&mut self, value: &Value, maximum: usize) -> Result<(), BoundError> {
        let (bytes, work) = owned_value_bound(
            value,
            maximum.checked_sub(self.work).ok_or(BoundError::Capacity)?,
        )?;
        self.work += work;
        self.add(bytes)
    }

    fn device(
        &mut self,
        name: &String,
        kind: &String,
        config: Option<&Value>,
        maximum: usize,
    ) -> Result<(), BoundError> {
        self.add(name.capacity())?;
        self.add(kind.capacity())?;
        if let Some(value) = config {
            self.json(value, maximum)?;
        }
        Ok(())
    }

    fn point(
        &mut self,
        name: &String,
        key: &String,
        unit: Option<&String>,
        config: &Value,
        maximum: usize,
    ) -> Result<(), BoundError> {
        self.add(name.capacity())?;
        self.add(key.capacity())?;
        if let Some(unit) = unit {
            self.add(unit.capacity())?;
        }
        self.json(config, maximum)
    }

    fn action(
        &mut self,
        name: &String,
        command: &String,
        inputs: &Parameters,
        maximum: usize,
    ) -> Result<(), BoundError> {
        self.add(name.capacity())?;
        self.add(command.capacity())?;
        self.vector(&inputs.0, maximum)?;
        for param in &inputs.0 {
            self.add(param.name.capacity())?;
            self.add(param.key.capacity())?;
            if let Some(value) = &param.default_value {
                self.json(value, maximum)?;
            }
            self.json(&param.driver_config, maximum)?;
        }
        Ok(())
    }

    fn new_points(&mut self, rows: &Vec<NewPoint>, maximum: usize) -> Result<(), BoundError> {
        self.vector(rows, maximum)?;
        for row in rows {
            self.point(
                &row.name,
                &row.key,
                row.unit.as_ref(),
                &row.driver_config,
                maximum,
            )?;
        }
        Ok(())
    }

    /// Count the owned output of device-only workbook mapping.
    pub fn devices(rows: &Vec<NewDevice>, maximum: usize) -> Result<Self, BoundError> {
        let mut total = Self::default();
        total.vector(rows, maximum)?;
        for row in rows {
            total.device(
                &row.device_name,
                &row.device_type,
                row.driver_config.as_ref(),
                maximum,
            )?;
        }
        Ok(total)
    }
    /// Count the owned output of combined device/point workbook mapping.
    pub fn imported_devices(
        rows: &Vec<ImportedDevicePoints>,
        maximum: usize,
    ) -> Result<Self, BoundError> {
        let mut total = Self::default();
        total.vector(rows, maximum)?;
        for row in rows {
            total.device(
                &row.device.device_name,
                &row.device.device_type,
                row.device.driver_config.as_ref(),
                maximum,
            )?;
            total.new_points(&row.points, maximum)?;
        }
        Ok(total)
    }
    /// Count the owned output of point-only workbook mapping.
    pub fn points(rows: &Vec<NewPoint>, maximum: usize) -> Result<Self, BoundError> {
        let mut total = Self::default();
        total.new_points(rows, maximum)?;
        Ok(total)
    }
    /// Count the owned output of action workbook mapping, including all parameter graphs.
    pub fn actions(rows: &Vec<NewAction>, maximum: usize) -> Result<Self, BoundError> {
        let mut total = Self::default();
        total.vector(rows, maximum)?;
        for row in rows {
            total.add(row.target.retained_bytes())?;
            total.action(&row.name, &row.command, &row.inputs, maximum)?;
        }
        Ok(total)
    }
}

impl C {
    /// Count the payload the SQLite writer will actually own after the handoff.
    pub fn retained_input(&self, maximum: usize) -> Result<ConfigurationFootprint, BoundError> {
        let mut total = ConfigurationFootprint::default();
        match self {
            C::CreateChannel(row) => {
                total.add(size_of_val(&**row))?;
                total.add(row.name.capacity())?;
                total.json(&row.driver_config, maximum)?;
            }
            C::UpdateChannel(row) => {
                total.add(size_of_val(&**row))?;
                total.add(row.name.capacity())?;
                total.vector(&row.retained_driver_fields, maximum)?;
                for field in &row.retained_driver_fields {
                    total.add(field.capacity())?;
                }
                total.json(&row.driver_config, maximum)?;
            }
            C::SetChannelStatus(_) | C::SetDeviceStatus(_) | C::DeleteChannel(_) => {}
            C::DeleteDevices(ids) | C::DeletePoints(ids) | C::DeleteActions(ids) => {
                total.vector(ids, maximum)?
            }
            C::CreateDevices(rows) => return ConfigurationFootprint::devices(rows, maximum),
            C::ImportDevicePoints(rows) => {
                return ConfigurationFootprint::imported_devices(rows, maximum)
            }
            C::CreatePoints(rows) => return ConfigurationFootprint::points(rows, maximum),
            C::CreateActions(rows) => return ConfigurationFootprint::actions(rows, maximum),
            C::UpdateDevices(rows) => {
                total.vector(rows, maximum)?;
                for row in rows {
                    total.device(
                        &row.device_name,
                        &row.device_type,
                        row.driver_config.as_ref().and_then(Option::as_ref),
                        maximum,
                    )?;
                }
            }
            C::UpdatePoints(rows) => {
                total.vector(rows, maximum)?;
                for row in rows {
                    total.point(
                        &row.name,
                        &row.key,
                        row.unit.as_ref().and_then(Option::as_ref),
                        &row.driver_config,
                        maximum,
                    )?;
                }
            }
            C::UpdateActions(rows) => {
                total.vector(rows, maximum)?;
                for row in rows {
                    total.add(row.target.retained_bytes())?;
                    total.action(&row.name, &row.command, &row.inputs, maximum)?;
                }
            }
        }
        Ok(total)
    }
}
