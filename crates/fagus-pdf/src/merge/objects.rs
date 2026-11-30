//! Reading objects of a PDF to merge and writing them into the merged PDF.

use std::fmt::Write as _;

use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, MaybeRef, Name, Object};

/// How deep the objects a value refers to are written into it, and how many at most.
pub(super) const DEPTH: u8 = 4;
const OBJECTS: usize = 256;

/// The object an item of an array or dictionary is, or refers to.
pub(super) fn resolve<'a>(pdf: &'a Pdf, item: MaybeRef<Object<'a>>) -> Option<Object<'a>> {
    match item {
        MaybeRef::NotRef(object) => Some(object),
        MaybeRef::Ref(reference) => pdf.xref().get::<Object<'_>>(reference.into()),
    }
}

/// Writes `object` as a direct object: the objects it refers to are written into it, to `depth`
/// levels and up to a few hundred objects, and as `null` beyond. Streams, and the objects that
/// belong to the document's structure (pages, annotations, structure elements), are `null` as
/// well, so that a value never takes them over.
pub(super) fn direct(out: &mut String, pdf: &Pdf, object: &Object<'_>, depth: u8) {
    let mut budget = OBJECTS;
    write(out, pdf, object, depth, &mut budget);
}

fn write(out: &mut String, pdf: &Pdf, object: &Object<'_>, depth: u8, budget: &mut usize) {
    *budget = budget.saturating_sub(1);
    match object {
        Object::Null(_) | Object::Stream(_) => out.push_str("null"),
        Object::Boolean(value) => out.push_str(if *value { "true" } else { "false" }),
        Object::Number(value) => number(out, value.as_f64()),
        Object::String(value) => string(out, value.as_bytes()),
        Object::Name(value) => name(out, value.as_ref()),
        Object::Array(items) => {
            out.push('[');
            for (index, item) in items.raw_iter().enumerate() {
                if index > 0 {
                    out.push(' ');
                }
                item_value(out, pdf, item, depth, budget);
            }
            out.push(']');
        }
        Object::Dict(dict) => {
            if structural(dict) {
                out.push_str("null");
                return;
            }
            out.push_str("<<");
            for key in dict.keys() {
                let Some(item) = dict.get_raw::<Object<'_>>(key.as_ref()) else {
                    continue;
                };
                name(out, key.as_ref());
                out.push(' ');
                item_value(out, pdf, item, depth, budget);
            }
            out.push_str(">>");
        }
    }
}

fn item_value(out: &mut String, pdf: &Pdf, item: MaybeRef<Object<'_>>, depth: u8, budget: &mut usize) {
    match item {
        MaybeRef::NotRef(object) if *budget > 0 => write(out, pdf, &object, depth, budget),
        MaybeRef::Ref(_) if depth == 0 || *budget == 0 => out.push_str("null"),
        MaybeRef::Ref(reference) => match pdf.xref().get::<Object<'_>>(reference.into()) {
            Some(object) => write(out, pdf, &object, depth - 1, budget),
            None => out.push_str("null"),
        },
        MaybeRef::NotRef(_) => out.push_str("null"),
    }
}

/// Whether a dictionary is a page, an annotation, a structure element or another object of the
/// document's structure.
fn structural(dict: &Dict<'_>) -> bool {
    dict.get::<Name<'_>>(b"Type").is_some_and(|kind| {
        matches!(
            kind.as_ref(),
            b"Page"
                | b"Pages"
                | b"Annot"
                | b"Catalog"
                | b"StructElem"
                | b"StructTreeRoot"
                | b"MCR"
                | b"OBJR"
                | b"Metadata"
        )
    }) || dict.contains_key(b"Parent")
}

/// A number: whole numbers as integers, others with at most six decimals.
pub(super) fn number(out: &mut String, value: f64) {
    if !value.is_finite() {
        out.push('0');
    } else if value.fract() == 0.0 && value.abs() < 1e15 {
        let _ = write!(out, "{}", value as i64);
    } else {
        let text = format!("{value:.6}");
        let text = text.trim_end_matches('0').trim_end_matches('.');
        out.push_str(if text == "-0" { "0" } else { text });
    }
}

/// A string, in hexadecimal.
pub(super) fn string(out: &mut String, bytes: &[u8]) {
    out.push('<');
    for byte in bytes {
        let _ = write!(out, "{byte:02X}");
    }
    out.push('>');
}

/// A name, with its slash: bytes other than regular printable characters as `#` and two
/// hexadecimal digits.
pub(super) fn name(out: &mut String, bytes: &[u8]) {
    out.push('/');
    for &byte in bytes {
        if byte.is_ascii_graphic() && !b"()<>[]{}/%#".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "#{byte:02X}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PDF of `objects`, numbered from 1, the first the catalog.
    fn pdf(objects: &[&str]) -> Pdf {
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        Pdf::new(out).expect("a PDF")
    }

    #[test]
    fn writes_values_directly() {
        let pdf = pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>",
            "[1 0.5 (a\\)) /N#20x 5 0 R 3 0 R 9 0 R]",
            "<< /O /Layout /S 5 0 R >>",
        ]);
        let array = pdf
            .xref()
            .get::<Object<'_>>(hayro_syntax::object::ObjectIdentifier::new(4, 0))
            .expect("the array");
        let mut out = String::new();
        direct(&mut out, &pdf, &array, DEPTH);
        // The dictionary that refers to itself ends where the depth does; the page, and the
        // object that does not exist, are null.
        assert_eq!(
            out,
            "[1 0.5 <6129> /N#20x <</O /Layout/S <</O /Layout/S <</O /Layout/S <</O /Layout/S null>>>>>>>> null null]"
        );
        let mut out = String::new();
        for value in [0.0, -2.0, 1.25, 1.0 / 3.0, -0.000_000_1, f64::NAN] {
            number(&mut out, value);
            out.push(' ');
        }
        assert_eq!(out, "0 -2 1.25 0.333333 0 0 ");
    }
}
