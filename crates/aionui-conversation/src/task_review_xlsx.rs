//! Small, read-only worksheet excerpt from an already verified XLSX buffer.

#![cfg(unix)]

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use aionui_api_types::TaskReviewFilePreview;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::task_review_file::{open_preview_archive, read_preview_xml};

const ROWS: usize = 20;
const COLS: usize = 10;
const MAX_CELL: usize = 120;
const META_LIMIT: u64 = 512 * 1024;
const SHEET_LIMIT: u64 = 2 * 1024 * 1024;
const REL_TYPE: &[&str] = &[
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet",
    "http://purl.oclc.org/ooxml/officeDocument/relationships/worksheet",
];

pub(crate) fn preview(bytes: &[u8]) -> Option<TaskReviewFilePreview> {
    let mut zip = open_preview_archive(bytes)?;
    let relations = read_preview_xml(&mut zip, "xl/_rels/workbook.xml.rels", META_LIMIT)?;
    let workbook = read_preview_xml(&mut zip, "xl/workbook.xml", META_LIMIT)?;
    let (sheet, part) = visible_sheet(&workbook, &worksheet_targets(&relations)?)?;
    let xml = read_preview_xml(&mut zip, &part, SHEET_LIMIT)?;
    let (cells, mut truncated) = read_cells(&xml)?;
    let needed: HashSet<_> = cells
        .values()
        .filter_map(|value| match value {
            CellValue::Shared(index) => Some(*index),
            CellValue::Text(_) => None,
        })
        .collect();
    let strings = if needed.is_empty() {
        HashMap::new()
    } else {
        let xml = read_preview_xml(&mut zip, "xl/sharedStrings.xml", SHEET_LIMIT)?;
        read_strings(&xml, &needed)?
    };

    let height = cells.keys().map(|&(r, _)| r + 1).max().unwrap_or(0);
    let width = cells.keys().map(|&(_, c)| c + 1).max().unwrap_or(0);
    let mut rows = vec![vec![String::new(); width]; height];
    for ((row, col), value) in cells {
        let text = match &value {
            CellValue::Text(text) => text,
            CellValue::Shared(index) => strings.get(index)?,
        };
        rows[row][col] = bounded(text, &mut truncated);
    }
    Some(TaskReviewFilePreview::Table {
        sheet: bounded(&sheet, &mut truncated),
        rows,
        truncated,
    })
}

fn reader(xml: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    reader
}

fn attr<'a>(element: &'a BytesStart<'_>, name: &str) -> Option<&'a str> {
    let value = element.try_get_attribute(name).ok()??.value;
    match value {
        Cow::Borrowed(value) => Some(value),
        Cow::Owned(_) => None,
    }
}

fn worksheet_targets(xml: &str) -> Option<HashMap<String, String>> {
    let mut reader = reader(xml);
    let mut result = HashMap::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "Relationship" => {
                if !REL_TYPE.contains(&attr(&e, "Type")?) || attr(&e, "TargetMode").is_some_and(|m| m != "Internal") {
                    continue;
                }
                let id = attr(&e, "Id")?;
                let target = attr(&e, "Target")?;
                let leaf = target
                    .strip_prefix("/xl/worksheets/")
                    .or_else(|| target.strip_prefix("worksheets/"));
                if let Some(leaf) = leaf.filter(|leaf| {
                    leaf.len() <= 128
                        && leaf.ends_with(".xml")
                        && leaf
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                }) {
                    result
                        .insert(id.to_owned(), format!("xl/worksheets/{leaf}"))
                        .is_none()
                        .then_some(())?;
                }
            }
            Event::DocType(_) => return None,
            Event::Eof => return Some(result),
            _ => {}
        }
    }
}

fn visible_sheet(xml: &str, targets: &HashMap<String, String>) -> Option<(String, String)> {
    let mut reader = reader(xml);
    let mut candidate = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if candidate.is_none() && e.local_name().as_ref() == "sheet" => {
                if attr(&e, "state").is_some_and(|state| state != "visible") {
                    continue;
                }
                if let Some(part) = attr(&e, "r:id").and_then(|id| targets.get(id)) {
                    candidate = Some((
                        quick_xml::escape::unescape(attr(&e, "name")?).ok()?.into_owned(),
                        part.clone(),
                    ));
                }
            }
            Event::DocType(_) => return None,
            Event::Eof => return candidate,
            _ => {}
        }
    }
}

#[derive(Debug)]
enum CellValue {
    Text(String),
    Shared(usize),
}

type Cells = HashMap<(usize, usize), CellValue>;

fn read_cells(xml: &str) -> Option<(Cells, bool)> {
    let mut reader = reader(xml);
    let mut cells = HashMap::new();
    let mut in_data = false;
    let mut found_data = false;
    let mut truncated = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "sheetData" => {
                if found_data {
                    return None;
                }
                in_data = true;
                found_data = true;
            }
            Event::End(e) if e.local_name().as_ref() == "sheetData" => in_data = false,
            Event::Start(e) if in_data && e.local_name().as_ref() == "c" => {
                let (row, col) = coordinates(attr(&e, "r")?)?;
                if row >= ROWS || col >= COLS {
                    truncated = true;
                    reader.read_to_end(e.name()).ok()?;
                } else if let Some(value) = read_cell(&mut reader, attr(&e, "t").unwrap_or_default())? {
                    cells.insert((row, col), value).is_none().then_some(())?;
                }
            }
            Event::DocType(_) => return None,
            Event::Eof => return (found_data && !in_data).then_some((cells, truncated)),
            _ => {}
        }
    }
}

fn coordinates(reference: &str) -> Option<(usize, usize)> {
    let letters = reference.bytes().take_while(u8::is_ascii_uppercase).count();
    if !(1..=3).contains(&letters) || reference.len() > 10 {
        return None;
    }
    let (col, row) = reference.split_at(letters);
    if row.is_empty() || !row.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let col = col.bytes().fold(0, |n, b| n * 26 + usize::from(b - b'A' + 1));
    Some((row.parse::<usize>().ok()?.checked_sub(1)?, col - 1))
}

fn read_cell(reader: &mut Reader<&[u8]>, cell_type: &str) -> Option<Option<CellValue>> {
    let mut val = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => match e.local_name().as_ref() {
                "v" if cell_type != "inlineStr" => val = leaf_text(reader, &e)?.into_owned(),
                "t" if cell_type == "inlineStr" => val.push_str(&leaf_text(reader, &e)?),
                // In particular, skip formula expressions and never run or expose them.
                "f" | "rPh" => {
                    reader.read_to_end(e.name()).ok()?;
                }
                _ => {}
            },
            Event::End(e) if e.local_name().as_ref() == "c" => break,
            Event::DocType(_) | Event::Eof => return None,
            _ => {}
        }
    }
    if val.is_empty() {
        return Some(None);
    }
    let value = match cell_type {
        "s" => CellValue::Shared(val.trim().parse().ok()?),
        "b" => CellValue::Text(match val.as_str() {
            "0" => "FALSE".into(),
            "1" => "TRUE".into(),
            _ => val,
        }),
        _ => CellValue::Text(val),
    };
    Some(Some(value))
}

fn read_strings(xml: &str, needed: &HashSet<usize>) -> Option<HashMap<usize, String>> {
    let mut reader = reader(xml);
    let mut index = 0;
    let mut strings = HashMap::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "si" => {
                if needed.contains(&index) {
                    let mut text = String::new();
                    loop {
                        match reader.read_event().ok()? {
                            Event::Start(e) if e.local_name().as_ref() == "t" => {
                                text.push_str(&leaf_text(&mut reader, &e)?)
                            }
                            Event::Start(e) if e.local_name().as_ref() == "rPh" => {
                                reader.read_to_end(e.name()).ok()?;
                            }
                            Event::End(e) if e.local_name().as_ref() == "si" => break,
                            Event::DocType(_) | Event::Eof => return None,
                            _ => {}
                        }
                    }
                    strings.insert(index, text);
                } else {
                    reader.read_to_end(e.name()).ok()?;
                }
                index += 1;
            }
            Event::DocType(_) => return None,
            Event::Eof => return Some(strings),
            _ => {}
        }
    }
}

fn leaf_text<'a>(reader: &mut Reader<&'a [u8]>, element: &BytesStart<'_>) -> Option<Cow<'a, str>> {
    let raw = reader.read_text(element.name()).ok()?.into_inner();
    if raw.contains('<') {
        return None;
    }
    match raw {
        Cow::Borrowed(value) => quick_xml::escape::unescape(value).ok(),
        Cow::Owned(value) => Some(Cow::Owned(quick_xml::escape::unescape(&value).ok()?.into_owned())),
    }
}

fn bounded(value: &str, truncated: &mut bool) -> String {
    let mut chars = value.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let mut output: String = chars.by_ref().take(MAX_CELL).collect();
    if chars.next().is_some() {
        *truncated = true;
        output.push('…');
    }
    output
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use super::*;

    fn zipped(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, xml) in parts {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    const BOOK: &str = r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>
        <sheet name="Hidden" state="veryHidden" r:id="hide"/><sheet name="外部" r:id="external"/>
        <sheet name="核对 &amp; 汇总" r:id="real"/></sheets></workbook>"#;
    const RELS: &str = r#"<Relationships>
        <Relationship Id="hide" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/hide.xml"/>
        <Relationship Id="external" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" TargetMode="External" Target="https://example.invalid/sheet.xml"/>
        <Relationship Id="real" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/real.xml"/>
        </Relationships>"#;

    #[test]
    fn task_review_xlsx_first_visible_cells_are_bounded_and_formulas_not_recalculated() {
        let hidden = r#"<worksheet><sheetData><row><c r="A1"><v>PRIVATE</v></c></row></sheetData></worksheet>"#;
        let visible = r#"<worksheet><sheetData><row>
          <c r="A1" t="s"><v>0</v></c><c r="C1"><f>1+2</f><v>42</v></c>
          <c r="E1"><f>WEBSERVICE("https://example.invalid")</f><v/></c><c r="K1"><v>99</v></c></row>
          <row><c r="B2" t="inlineStr"><is><t>&lt;b&gt;甲 &amp; 乙&lt;/b&gt;</t></is></c></row>
          <row><c r="A21"><v>5</v></c></row>
        </sheetData></worksheet>"#;
        let shared =
            r#"<sst uniqueCount="18446744073709551615"><si><r><t>first </t></r><r><t>&amp; second</t></r></si></sst>"#;
        assert_eq!(
            preview(&zipped(&[
                ("xl/workbook.xml", BOOK),
                ("xl/_rels/workbook.xml.rels", RELS),
                ("xl/worksheets/hide.xml", hidden),
                ("xl/worksheets/real.xml", visible),
                ("xl/sharedStrings.xml", shared),
            ])),
            Some(TaskReviewFilePreview::Table {
                sheet: "核对 & 汇总".into(),
                rows: vec![
                    vec!["first & second".into(), "".into(), "42".into()],
                    vec!["".into(), "<b>甲 & 乙</b>".into(), "".into()],
                ],
                truncated: true,
            })
        );
    }

    #[test]
    fn task_review_xlsx_rejects_dtd_unsafe_targets_and_invalid_index() {
        let invalid_targets = RELS.replace("/xl/worksheets/real.xml", "worksheets/../private.xml");
        assert!(
            preview(&zipped(&[
                ("xl/workbook.xml", BOOK),
                ("xl/_rels/workbook.xml.rels", &invalid_targets)
            ]))
            .is_none()
        );
        let dtd = r#"<!DOCTYPE worksheet [<!ENTITY local SYSTEM "file:///not-a-fixture">]><worksheet><sheetData/></worksheet>"#;
        assert!(read_cells(dtd).is_none());
        let xml = r#"<worksheet><sheetData><row><c r="A1" t="s"><v>1000000</v></c></row></sheetData></worksheet>"#;
        assert!(
            preview(&zipped(&[
                ("xl/workbook.xml", BOOK),
                ("xl/_rels/workbook.xml.rels", RELS),
                ("xl/worksheets/real.xml", xml),
                ("xl/sharedStrings.xml", "<sst><si><t>unused</t></si></sst>"),
            ]))
            .is_none()
        );
        let mut truncated = false;
        assert_eq!(
            bounded(&"中".repeat(121), &mut truncated),
            format!("{}…", "中".repeat(120))
        );
        assert!(truncated);
    }
}
