//! Fresh ZIP members cannot authorize incomplete or unrelated OPC UA evidence.
use super::{inspect, POINTS, STRINGS};
use anyhow::Result as AnyhowResult;
use std::io::{Cursor, Write};
use zip::{write::SimpleFileOptions, ZipWriter};

const HEADERS: &str =
    r#"<row r="1"><c r="H1" t="s"><v>0</v></c><c r="I1" t="s"><v>1</v></c></row>"#;
const LIVE: &str = r#"<row r="2"><c r="H2" t="s"><v>2</v></c><c r="I2" t="s"><v>3</v></c></row>"#;
const END: &str = "</sheetData></worksheet>";

fn workbook(rows: &str, end: &str) -> AnyhowResult<Vec<u8>> {
    let sheet = format!("<worksheet><sheetData>{HEADERS}{rows}{end}");
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in [
        ("xl/workbook.xml",r#"<workbook><sheets><sheet name="Overview" r:id="rId1"/><sheet name="Points" r:id="rId2"/></sheets></workbook>"#),
        ("xl/_rels/workbook.xml.rels",r#"<Relationships><Relationship Id="rId2" Target="worksheets/sheet2.xml"/></Relationships>"#),
        (STRINGS,"<sst><si><t>NodeId</t></si><si><t>Browse Path</t></si><si><t>ns=1;s=real&amp;1</t></si><si><t>/Objects/real</t></si><si><t>hidden</t></si></sst>"),
        ("xl/worksheets/sheet1.xml", r#"<worksheet><sheetData><row r="2"><c r="H2" t="s"><v>4</v></c></row></sheetData></worksheet>"#),
        (POINTS,&sheet)
    ] {
        zip.start_file(name, SimpleFileOptions::default())?;
        zip.write_all(text.as_bytes())?;
    }
    Ok(zip.finish()?.into_inner())
}

#[test]
fn points_evidence_requires_complete_cells_in_the_selected_worksheet() -> AnyhowResult<()> {
    assert_eq!(inspect(&workbook("", END)?)?, "NodeId\nBrowse Path\n");
    assert_eq!(
        inspect(&workbook(LIVE, END)?)?,
        "NodeId\nns=1;s=real&1\nBrowse Path\n/Objects/real\n"
    );
    for (rows, end) in [
        (LIVE.to_owned(), ""),
        (LIVE.replace("<v>2</v>", "<v>2</v><v>4</v>"), END),
        (LIVE.replace("I2", "I3"), END),
        (LIVE.replace("<v>3</v>", "<v>999</v>"), END),
        (format!("</sheetData>{LIVE}"), "</worksheet>"),
        (format!("{LIVE}{LIVE}"), END),
        (LIVE.replace("<v>3</v>", "<v>3</v><c r=\"H2\"/>"), END),
    ] {
        assert!(
            inspect(&workbook(&rows, end)?).is_err(),
            "Accepted {rows}{end}"
        );
    }
    Ok(())
}
