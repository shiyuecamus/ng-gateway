//! Inspect only the populated NodeId and Browse Path cells of the exported Points sheet.
use anyhow::{ensure, Context, Result as AnyhowResult};
use quick_xml::{
    escape,
    events::{BytesStart, Event},
    Reader,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Cursor, Read, Write},
};
use zip::ZipArchive;

const LIMIT: usize = 8 * 1024 * 1024;
const STRINGS: &str = "xl/sharedStrings.xml";
const POINTS: &str = "xl/worksheets/sheet2.xml";

/// A complete ZIP member can still end halfway through its XML document.
fn validate_part(xml: &str, root: &str) -> AnyhowResult<()> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::<String>::new();
    let mut seen = false;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                let qname = tag.name();
                let name = qname.as_ref();
                ensure!(
                    stack.len() < 32,
                    "Exported workbook XML is too deeply nested"
                );
                if stack.is_empty() {
                    ensure!(!seen && name == root, "Unexpected workbook XML root");
                    seen = true;
                }
                let parent = stack.last().map(String::as_str);
                let expected = match name {
                    "sheet" => Some("sheets"),
                    "sheets" => Some("workbook"),
                    "Relationship" => Some("Relationships"),
                    "si" => Some("sst"),
                    "sheetData" => Some("worksheet"),
                    "row" => Some("sheetData"),
                    "c" => Some("row"),
                    "v" => Some("c"),
                    _ => None,
                };
                if let Some(expected) = expected {
                    ensure!(parent == Some(expected), "Misplaced {name} in {root}");
                }
                ensure!(!matches!(parent, Some("v" | "t")), "Nested workbook text");
                if matches!(event, Event::Start(_)) {
                    stack.push(name.to_owned());
                } else {
                    ensure!(!matches!(name, "row" | "v" | "c"), "Empty Points element");
                }
            }
            Event::End(_) => {
                stack.pop().context("Extra workbook XML end tag")?;
            }
            Event::Text(t) if stack.is_empty() => {
                ensure!(t.trim().is_empty(), "Text outside workbook XML")
            }
            Event::DocType(_) | Event::CData(_) => anyhow::bail!("Unexpected workbook declaration"),
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(seen && stack.is_empty(), "Truncated workbook XML");
    Ok(())
}

fn content(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    member: &str,
    root: &str,
) -> AnyhowResult<String> {
    let file = archive.by_name(member)?;
    let size = usize::try_from(file.size())?;
    ensure!(
        file.is_file() && !file.is_symlink() && size <= LIMIT,
        "Invalid workbook entry {member}"
    );
    let mut xml = String::new();
    file.take((size + 1) as u64).read_to_string(&mut xml)?;
    ensure!(xml.len() == size, "Workbook XML length mismatch");
    validate_part(&xml, root)?;
    Ok(xml)
}

fn attribute(tag: &BytesStart<'_>, name: &str) -> AnyhowResult<String> {
    let attr = tag
        .try_get_attribute(name)?
        .context("Missing exported workbook attribute")?;
    Ok(attr.value.into_owned())
}

fn strings(xml: &str) -> AnyhowResult<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut values = Vec::new();
    let mut current = None;
    loop {
        match reader.read_event()? {
            Event::Start(tag) if tag.name().as_ref() == "si" => {
                ensure!(
                    current.replace(String::new()).is_none(),
                    "Nested shared string"
                );
            }
            Event::Start(tag) if tag.name().as_ref() == "t" => {
                let value = reader.read_text(tag.name())?;
                current
                    .as_mut()
                    .context("Text outside a shared string")?
                    .push_str(&escape::unescape(&value)?);
            }
            Event::End(tag) if tag.name().as_ref() == "si" => {
                values.push(current.take().context("No open shared string")?)
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(
        current.is_none() && !values.is_empty(),
        "Invalid shared string table"
    );
    Ok(values)
}

fn inspect(bytes: &[u8]) -> AnyhowResult<String> {
    ensure!(bytes.len() <= LIMIT, "Oversized OPC UA workbook");
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    let mut names = BTreeSet::new();
    let mut remaining = LIMIT as u64;
    for i in 0..zip.len() {
        let file = zip.by_index(i)?;
        ensure!(
            !file.is_symlink()
                && file.enclosed_name().is_some()
                && names.insert(file.name()?.to_lowercase()),
            "Duplicate or redirected workbook entry"
        );
        remaining = remaining
            .checked_sub(file.size())
            .context("Oversized expanded workbook")?;
    }
    let book = content(&mut zip, "xl/workbook.xml", "workbook")?;
    let mut sheets = Reader::from_str(&book);
    let mut declared = Vec::new();
    loop {
        match sheets.read_event()? {
            Event::Empty(tag) | Event::Start(tag) if tag.name().as_ref() == "sheet" => {
                declared.push((attribute(&tag, "name")?, attribute(&tag, "r:id")?));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(
        declared
            == [
                ("Overview".into(), "rId1".into()),
                ("Points".into(), "rId2".into())
            ],
        "Unexpected sheet names or relationship IDs"
    );
    let rels = content(&mut zip, "xl/_rels/workbook.xml.rels", "Relationships")?;
    let mut reader = Reader::from_str(&rels);
    let mut found = false;
    loop {
        match reader.read_event()? {
            Event::Empty(tag) | Event::Start(tag)
                if tag.name().as_ref() == "Relationship" && attribute(&tag, "Id")? == "rId2" =>
            {
                ensure!(
                    !found
                        && attribute(&tag, "Target")? == "worksheets/sheet2.xml"
                        && tag.try_get_attribute("TargetMode")?.is_none(),
                    "Foreign Points relationship"
                );
                found = true;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(found, "Missing Points relationship");
    let values = strings(&content(&mut zip, STRINGS, "sst")?)?;
    let sheet = content(&mut zip, POINTS, "worksheet")?;
    let mut entries = BTreeMap::new();
    let mut reader = Reader::from_str(&sheet);
    let mut current = None;
    let mut rows = 0;
    loop {
        match reader.read_event()? {
            Event::Start(tag) if tag.name().as_ref() == "row" => {
                rows += 1;
                ensure!(
                    attribute(&tag, "r")? == rows.to_string(),
                    "Missing or repeated point row"
                );
            }
            Event::Start(tag) if tag.name().as_ref() == "c" => {
                let name = attribute(&tag, "r")?;
                if name == format!("H{rows}") || name == format!("I{rows}") {
                    ensure!(
                        current.is_none() && attribute(&tag, "t")? == "s",
                        "Unexpected node storage"
                    );
                    current = Some((name, None));
                }
            }
            Event::Start(tag) if tag.name().as_ref() == "v" && current.is_some() => {
                let index = reader.read_text(tag.name())?.parse::<usize>()?;
                let (_, slot) = current.as_mut().context("No cell")?;
                ensure!(slot.replace(index).is_none(), "Repeated cell value");
            }
            Event::End(tag) if tag.name().as_ref() == "c" => {
                if let Some((name, index)) = current.take() {
                    let value = values
                        .get(index.context("Empty node cell")?)
                        .context("Unbound node text")?;
                    ensure!(
                        entries.insert(name, value.as_str()).is_none(),
                        "Repeated node cell"
                    );
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(
        entries.len() == rows * 2
            && entries.get("H1") == Some(&"NodeId")
            && entries.get("I1") == Some(&"Browse Path"),
        "Missing Points fields"
    );
    let mut output = String::new();
    for value in entries.into_values() {
        ensure!(
            output.len() + value.len() < LIMIT,
            "Oversized exported node list"
        );
        output.push_str(value);
        output.push('\n');
    }
    Ok(output)
}

pub(super) fn run() -> AnyhowResult<()> {
    let mut bytes = Vec::new();
    io::stdin().take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    io::stdout().lock().write_all(inspect(&bytes)?.as_bytes())?;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/exported_nodes.rs"]
mod tests;
