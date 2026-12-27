//! Single-sheet, literal engineering tables for offline commissioning.
//! Data is retained by row, never expanded to a sparse worksheet's dense rectangle.

use super::{invalid, limit, preflight, Purpose, TemplateReadLimits};
use crate::error::DriverResult;
use calamine::{DataRef, Reader, SheetType, SheetVisible, Xlsx};
use ng_gateway_models::commissioning::Protocol;
use rust_xlsxwriter::{Color, Format, Workbook};
use std::{io::Cursor, mem::size_of};

/// The sheet name, column layout and interpretation change together.
pub const WORKBOOK_EDITION: u16 = 1;
/// Data and control declarations use different roles in the same file.
pub const HEADERS: [&str; 9] = [
    "kind",
    "device",
    "name",
    "key",
    "data_type",
    "unit",
    "access_mode",
    "address",
    "configuration",
];

/// The literal values of a contiguous row after validating the layout.
#[derive(Debug)]
pub struct Row {
    /// One physical worksheet row, retaining empty fields.
    pub fields: [String; HEADERS.len()],
}

impl Row {
    fn bytes(&self) -> usize {
        self.fields.iter().map(String::capacity).sum()
    }
}

/// The original workbook and the exact rows extracted from those bytes in a bounded job.
#[derive(Debug)]
pub struct Table {
    protocol: Protocol,
    original: Vec<u8>,
    rows: Vec<Row>,
    text_bytes: usize,
}

fn sheet(protocol: Protocol) -> String {
    format!("NG.{protocol}.v{WORKBOOK_EDITION}")
}

fn literal(cell: DataRef<'_>, row: u32, column: u32, maximum: usize) -> DriverResult<String> {
    let numeric = matches!(column, 1 | 4 | 6 | 7 | 8);
    match cell {
        DataRef::Empty => Ok(String::new()),
        DataRef::String(text) if text.len() <= maximum => Ok(text),
        DataRef::SharedString(text) if text.len() <= maximum => Ok(text.to_owned()),
        DataRef::String(_) | DataRef::SharedString(_) => Err(limit("workbook cell bytes")),
        DataRef::Int(n) if numeric && u32::try_from(n).is_ok() => Ok(n.to_string()),
        DataRef::Float(n)
            if numeric && n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&n) =>
        {
            Ok((n as u32).to_string())
        }
        _ => Err(invalid(format!(
            "row {}, column {} must be literal text or an exact unsigned coordinate",
            row + 1,
            column + 1
        ))),
    }
}

impl Table {
    /// Produce a blank sheet. No example row is ever imported by accident.
    pub fn template(protocol: Protocol) -> DriverResult<Workbook> {
        let mut book = Workbook::new();
        let page = book.add_worksheet();
        page.set_name(sheet(protocol)).map_err(invalid)?;
        page.set_freeze_panes(1, 0).map_err(invalid)?;
        let header = Format::new()
            .set_bold()
            .set_background_color(Color::RGB(0x1A4667))
            .set_font_color(Color::White);
        let text = Format::new().set_num_format("@");
        for (i, name) in HEADERS.iter().enumerate() {
            let col = u16::try_from(i).map_err(invalid)?;
            page.set_column_width(col, [18, 22, 28, 28, 14, 14, 18, 46, 72][i])
                .map_err(invalid)?;
            page.set_column_format(col, &text).map_err(invalid)?;
            page.write_string_with_format(0, col, *name, &header)
                .map_err(invalid)?;
        }
        Ok(book)
    }

    /// Parse under the host's existing workbook slot and full expansion reservation.
    /// The callback also observes cancellation and the original monotonic arrival deadline.
    pub fn read<F>(
        original: Vec<u8>,
        protocol: Protocol,
        limits: &TemplateReadLimits,
        mut check: F,
    ) -> DriverResult<Self>
    where
        F: FnMut() -> DriverResult<()>,
    {
        let mut source = Cursor::new(original.as_slice());
        let restricted = TemplateReadLimits {
            max_sheets: 1,
            ..*limits
        };
        preflight(&mut source, &restricted, Purpose::Commissioning, &mut check)?;
        check()?;
        let mut book = Xlsx::new(source).map_err(invalid)?;
        let name = sheet(protocol);
        let [meta] = book.sheets_metadata() else {
            return Err(invalid("expected one commissioning sheet"));
        };
        if meta.name != name
            || meta.typ != SheetType::WorkSheet
            || meta.visible != SheetVisible::Visible
        {
            return Err(invalid(format!("expected one visible {name} worksheet")));
        }
        let mut reader = book.worksheet_cells_reader(&name).map_err(invalid)?;
        let mut rows = Vec::new();
        let mut text_bytes = 0usize;
        let mut current = Row {
            fields: Default::default(),
        };
        let mut visited = 0usize;
        let mut last = None;
        let mut expected = 0;
        let mut cells = 0usize;
        while let Some(cell) = reader.next_cell_with_formula_metadata().map_err(invalid)? {
            check()?;
            let (row, column) = cell.pos;
            visited += 1;
            if visited > limits.max_cells
                || column >= limits.max_columns
                || row >= limits.max_rows
                || column as usize >= HEADERS.len()
            {
                return Err(limit("commissioning sheet dimensions"));
            }
            if last.is_some_and(|position| position >= cell.pos) {
                return Err(invalid(format!(
                    "row {} has repeated or unordered cells",
                    row + 1
                )));
            }
            last = Some(cell.pos);
            if cell.formula.is_some() {
                return Err(invalid(format!("row {} contains a formula", row + 1)));
            }
            let value = literal(cell.value, row, column, limits.max_cell_bytes)?;
            cells = cells
                .checked_add(size_of::<DataRef<'_>>() + value.len())
                .ok_or_else(|| limit("cell data"))?;
            if cells > limits.max_cell_data_bytes {
                return Err(limit("workbook cell data bytes"));
            }
            if value.is_empty() {
                continue;
            }
            if row != expected {
                if row != expected + 1 {
                    return Err(invalid(format!("empty row {}", expected + 2)));
                }
                Self::finish_row(&mut rows, &mut text_bytes, expected, current, limits)?;
                current = Row {
                    fields: Default::default(),
                };
                expected = row;
            }
            current.fields[column as usize] = value;
        }
        Self::finish_row(&mut rows, &mut text_bytes, expected, current, limits)?;
        drop(reader);
        drop(book);
        check()?;
        if rows.is_empty() {
            return Err(invalid("a commissioning worksheet must contain data"));
        }
        Ok(Self {
            protocol,
            original,
            rows,
            text_bytes,
        })
    }

    fn finish_row(
        rows: &mut Vec<Row>,
        text_bytes: &mut usize,
        index: u32,
        current: Row,
        limits: &TemplateReadLimits,
    ) -> DriverResult<()> {
        // Account the header separately to distinguish it from a repeated header in the body.
        if index == 0 {
            if current.fields != HEADERS {
                return Err(invalid(
                    "use the original commissioning header and column order",
                ));
            }
            return Ok(());
        }
        let bytes = text_bytes
            .checked_add(current.bytes())
            .ok_or_else(|| limit("workbook mapped bytes"))?;
        let needed = rows.len() + 1;
        let capacity = if needed > rows.capacity() {
            needed
                .checked_next_power_of_two()
                .ok_or_else(|| limit("workbook rows"))?
                .min(limits.max_rows as usize)
        } else {
            rows.capacity()
        };
        if capacity < needed
            || capacity
                .saturating_mul(size_of::<Row>())
                .saturating_add(bytes)
                > limits.max_mapped_bytes
        {
            return Err(limit("workbook mapped bytes"));
        }
        if capacity > rows.capacity() {
            rows.try_reserve_exact(capacity - rows.len())
                .map_err(|_| limit("workbook row storage"))?;
        }
        *text_bytes = bytes;
        rows.push(current);
        Ok(())
    }

    /// Capacity retained by the independently charged input archive.
    pub fn archive_bytes(&self) -> usize {
        self.original.capacity()
    }
    /// Exact selected sheet protocol.
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }
    /// Number of typed data rows, excluding the header.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
    /// Budget for the row graph. Original file bytes have an independent upload owner.
    pub fn row_bytes(&self) -> usize {
        size_of::<Self>() + self.rows.capacity() * size_of::<Row>() + self.text_bytes
    }
    /// Transfer the original and its literal rows to the commissioning worker.
    pub fn into_parts(self) -> (Vec<u8>, Vec<Row>) {
        (self.original, self.rows)
    }
}
