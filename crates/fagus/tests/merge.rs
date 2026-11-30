//! Merging PDFs: the pages of PDFs Fagus wrote (also PDF/A, Factur-X, tagged, signed and with
//! forms) and of PDFs other programs wrote, one after another, read back with hayro-syntax (and
//! with qpdf and pdftotext where they are installed). What a merge takes over of a page and what
//! it leaves out, and the errors of PDFs it cannot merge.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use fagus::{
    Conformance, Date, Document, Encryption, Engine, Error, Limits, Merge, PageRanges, PdfError, Signature,
};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object};
use hayro_syntax::page::Rotation;

const CREATED: Date = Date::new(2026, 11, 27, 12, 0, 0);

fn engine() -> Engine {
    let mut engine = Engine::new();
    engine
        .add_font_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fonts"))
        .expect("fonts");
    engine
}

fn render(document: Document) -> Vec<u8> {
    engine().render(&document.created(CREATED)).expect("rendered").pdf
}

/// Pages of `text`, each its own page, of the size `size` (a value of `@page { size }`).
fn pages(size: &str, texts: &[&str]) -> Document {
    let body = texts
        .iter()
        .map(|text| format!("<p style='break-after: page'>{text}</p>"))
        .collect::<Vec<_>>()
        .concat();
    Document::html(format!(
        "<!doctype html><html lang=de><title>{}</title><style>@page {{ size: {size}; margin: 20mm }}</style>{body}",
        texts[0]
    ))
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../tests/corpus/images/media/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture")
}

/// A PDF file of `objects` (numbered from 1, the first the catalog), with a cross-reference
/// table.
fn handmade(objects: &[&str]) -> Vec<u8> {
    handmade_with(objects, "")
}

/// [`handmade`] with `trailer` added to the trailer dictionary.
fn handmade_with(objects: &[&str], trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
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
            "trailer\n<< /Size {} /Root 1 0 R{trailer} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// A content stream object that writes `text` in Helvetica.
fn text_stream(text: &str) -> String {
    let content = format!("BT /F1 12 Tf 20 20 Td ({text}) Tj ET");
    format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
}

/// A PDF another program could have written: three pages, the first upright, the second turned
/// with `/Rotate 90` and cropped, the third landscape and turned by 270 degrees, with the media
/// box inherited from the page tree; a link on the first page, an outline and a form field.
fn turned() -> Vec<u8> {
    handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /Outlines 11 0 R /AcroForm << /Fields [10 0 R] >> >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 /MediaBox [0 0 200 300] \
         /Resources << /Font << /F1 9 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 6 0 R /Annots [12 0 R 10 0 R] >>",
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R /Rotate 90 /CropBox [10 20 190 280] \
         /TrimBox [10 20 190 280] >>",
        "<< /Type /Page /Parent 2 0 R /Contents 8 0 R /MediaBox [0 0 400 250] /Rotate -90 >>",
        &text_stream("Erste Seite"),
        &text_stream("Zweite Seite"),
        &text_stream("Dritte Seite"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        "<< /FT /Tx /T (name) /Type /Annot /Subtype /Widget /Rect [20 100 180 120] /P 3 0 R >>",
        "<< /Type /Outlines /First 13 0 R /Last 13 0 R /Count 1 >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 20 100 40] /A << /S /URI /URI (https://example.com/) >> >>",
        "<< /Title (Anfang) /Parent 11 0 R /Dest [3 0 R /Fit] >>",
    ])
}

/// The media box, crop box and rotation (in degrees, clockwise) of each page of `pdf`.
fn boxes(pdf: &[u8]) -> Vec<([f64; 4], [f64; 4], u16)> {
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    pdf.pages()
        .iter()
        .map(|page| {
            let rect = |rect: hayro_syntax::object::Rect| [rect.x0, rect.y0, rect.x1, rect.y1];
            let degrees = match page.rotation() {
                Rotation::None => 0,
                Rotation::Horizontal => 90,
                Rotation::Flipped => 180,
                Rotation::FlippedHorizontal => 270,
            };
            (rect(page.media_box()), rect(page.crop_box()), degrees)
        })
        .collect()
}

/// How wide and high each page of `pdf` shows, in points, turned as viewers turn it.
fn sizes(pdf: &[u8]) -> Vec<(f32, f32)> {
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    pdf.pages()
        .iter()
        .map(|page| {
            let (width, height) = page.render_dimensions();
            ((width * 100.0).round() / 100.0, (height * 100.0).round() / 100.0)
        })
        .collect()
}

/// The keys of the document catalog of `pdf`.
fn catalog_keys(pdf: &[u8]) -> Vec<String> {
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    let catalog: Dict<'_> = pdf.xref().get(pdf.xref().root_id()).expect("a catalog");
    catalog
        .keys()
        .map(|key| String::from_utf8_lossy(key.as_ref()).into_owned())
        .collect()
}

/// Whether a page of `pdf` has annotations.
fn annotated(pdf: &[u8]) -> bool {
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    pdf.pages()
        .iter()
        .any(|page| page.raw().get::<Array<'_>>(b"Annots").is_some())
}

/// Whether `text` is in the objects of `pdf`, those in object streams too: its dictionary keys,
/// names and strings and the decoded data of its streams (the XMP metadata, attached files).
fn contains(pdf: &[u8], text: &str) -> bool {
    fn dump(object: &Object<'_>, out: &mut Vec<u8>, depth: u32) {
        if depth > 32 {
            return;
        }
        let dict = |dict: &Dict<'_>, out: &mut Vec<u8>| {
            for key in dict.keys() {
                out.push(b'/');
                out.extend_from_slice(key.as_ref());
                out.push(b' ');
                if let Some(MaybeRef::NotRef(value)) = dict.get_raw::<Object<'_>>(key.as_ref()) {
                    dump(&value, out, depth + 1);
                }
            }
        };
        match object {
            Object::Name(name) => {
                out.push(b'/');
                out.extend_from_slice(name.as_ref());
            }
            Object::String(string) => {
                out.push(b'(');
                out.extend_from_slice(string.as_ref());
                out.push(b')');
            }
            Object::Dict(entries) => dict(entries, out),
            Object::Array(items) => {
                for item in items.raw_iter() {
                    if let MaybeRef::NotRef(item) = item {
                        dump(&item, out, depth + 1);
                    }
                }
            }
            Object::Stream(stream) => {
                dict(stream.dict(), out);
                out.extend_from_slice(&stream.decoded().map(|data| data.to_vec()).unwrap_or_default());
            }
            _ => {}
        }
        out.push(b' ');
    }
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    let mut out = Vec::new();
    for object in pdf.objects() {
        dump(&object, &mut out, 0);
    }
    out.windows(text.len()).any(|window| window == text.as_bytes())
}

/// A file of its own in the temporary directory, removed when dropped.
struct Temporary(PathBuf);

impl Temporary {
    fn new(data: &[u8]) -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "fagus-merge-{}-{}.pdf",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, data).expect("written");
        Self(path)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The text of each page of `pdf` as pdftotext extracts it, unless pdftotext is not installed.
fn text(pdf: &[u8]) -> Option<Vec<String>> {
    let file = Temporary::new(pdf);
    let Ok(output) = Command::new("pdftotext")
        .args(["-layout", "-enc", "UTF-8"])
        .arg(&file.0)
        .arg("-")
        .output()
    else {
        eprintln!("pdftotext is not installed; the text is not checked");
        return None;
    };
    assert!(output.status.success(), "pdftotext failed");
    let text = String::from_utf8(output.stdout).expect("UTF-8");
    let mut pages: Vec<String> = text
        .split('\u{c}')
        .map(|page| page.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    // After the last page.
    if pages.last().is_some_and(String::is_empty) {
        pages.pop();
    }
    Some(pages)
}

/// Checks `pdf` with `qpdf --check`, unless qpdf is not installed.
fn qpdf_check(pdf: &[u8]) {
    let file = Temporary::new(pdf);
    let Ok(output) = Command::new("qpdf").arg("--check").arg(&file.0).output() else {
        eprintln!("qpdf is not installed; the merged PDFs are not checked with it");
        return;
    };
    let report =
        String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && report.contains("No syntax or stream encoding errors"),
        "qpdf --check: {report}"
    );
    assert!(!report.contains("WARNING"), "qpdf --check: {report}");
}

fn merged(merge: &Merge) -> Vec<u8> {
    let output = merge.write().expect("merged");
    assert_eq!(output.pages, sizes(&output.pdf).len());
    qpdf_check(&output.pdf);
    output.pdf
}

#[test]
fn puts_the_pages_of_pdfs_one_after_another() {
    let invoice = render(pages("A4", &["Rechnung 1", "Rechnung 1 Seite 2"]));
    let reminder = render(pages("A5 landscape", &["Mahnung 2"]));
    let letter = render(pages("letter", &["Brief 3"]));
    let output = fagus::merge([invoice.clone(), reminder.clone(), letter]).expect("merged");
    assert_eq!(output.pages, 4);
    assert!(output.timings.pdf > std::time::Duration::ZERO);
    assert_eq!(
        sizes(&output.pdf),
        [
            (594.96, 841.92),
            (594.96, 841.92),
            (594.96, 420.0),
            (612.0, 792.0)
        ]
    );
    qpdf_check(&output.pdf);
    if let Some(text) = text(&output.pdf) {
        assert_eq!(text, ["Rechnung 1", "Rechnung 1 Seite 2", "Mahnung 2", "Brief 3"]);
    }
    // The same PDF twice, and pages of it in another order and more than once.
    let merge = Merge::new()
        .add_pages(invoice.clone(), "2,1".parse().expect("pages"))
        .add(reminder)
        .add_pages(invoice, PageRanges::parse("2-, 2").expect("pages"));
    let pdf = merged(&merge);
    if let Some(text) = text(&pdf) {
        assert_eq!(
            text,
            [
                "Rechnung 1 Seite 2",
                "Rechnung 1",
                "Mahnung 2",
                "Rechnung 1 Seite 2",
                "Rechnung 1 Seite 2"
            ]
        );
    }
}

#[test]
fn reads_a_pdf_added_more_than_once_once() {
    // The same terms after each invoice: one PDF, shared, gives the PDF that copies of it give.
    let terms = std::sync::Arc::new(render(pages("A4", &["AGB 1", "AGB 2"])));
    let invoices: Vec<Vec<u8>> = (1..=3)
        .map(|number| render(pages("A4", &[&format!("Rechnung {number}")])))
        .collect();
    let mut shared = Merge::new();
    let mut copied = Merge::new();
    for invoice in &invoices {
        shared = shared
            .add(invoice.clone())
            .add_pages(std::sync::Arc::clone(&terms), "2".parse().expect("pages"));
        copied = copied
            .add(invoice.clone())
            .add_pages(terms.to_vec(), "2".parse().expect("pages"));
    }
    let pdf = merged(&shared);
    assert_eq!(pdf, merged(&copied));
    if let Some(text) = text(&pdf) {
        assert_eq!(
            text,
            [
                "Rechnung 1",
                "AGB 2",
                "Rechnung 2",
                "AGB 2",
                "Rechnung 3",
                "AGB 2"
            ]
        );
    }
}

#[test]
fn keeps_the_size_crop_box_and_rotation_of_pages() {
    let pdf = merged(&Merge::new().add(turned()).add(turned()));
    let original = boxes(&turned());
    let boxes = boxes(&pdf);
    assert_eq!(boxes.len(), 6);
    assert_eq!(boxes[..3], original[..]);
    assert_eq!(boxes[3..], original[..]);
    assert_eq!(
        boxes[..3],
        [
            ([0.0, 0.0, 200.0, 300.0], [0.0, 0.0, 200.0, 300.0], 0),
            ([0.0, 0.0, 200.0, 300.0], [10.0, 20.0, 190.0, 280.0], 90),
            ([0.0, 0.0, 400.0, 250.0], [0.0, 0.0, 400.0, 250.0], 270),
        ]
    );
    assert_eq!(sizes(&pdf)[..3], [(200.0, 300.0), (260.0, 180.0), (250.0, 400.0)]);
    if let Some(text) = text(&pdf) {
        assert_eq!(text[..3], ["Erste Seite", "Zweite Seite", "Dritte Seite"]);
    }
    // The trim box is left out, as are the link, the field, the outline and the form.
    assert!(contains(&turned(), "/TrimBox"));
    assert!(!contains(&pdf, "/TrimBox"));
    assert!(!annotated(&pdf));
    let keys = catalog_keys(&pdf);
    assert!(
        !keys.iter().any(|key| key == "Outlines" || key == "AcroForm"),
        "{keys:?}"
    );
}

#[test]
fn merges_pdfa_and_factur_x_into_a_pdf_without_their_attachments() {
    let xml = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/corpus/invoice/factur-x.xml"
    ))
    .expect("invoice XML");
    let invoice = render(
        pages("A4", &["Rechnung mit XML"])
            .conformance(Conformance::PdfA3b)
            .factur_x(xml),
    );
    assert!(contains(&invoice, "factur-x.xml"));
    assert!(contains(&invoice, "pdfaid"));
    let archived = render(pages("A4", &["Archiv 1b"]).conformance(Conformance::PdfA1b));
    let modern = render(pages("A4", &["Archiv 4"]).conformance(Conformance::PdfA4));
    assert!(modern.starts_with(b"%PDF-2.0"));

    let output = Merge::new()
        .add(invoice.clone())
        .add(archived.clone())
        .write()
        .expect("merged");
    assert!(output.pdf.starts_with(b"%PDF-1.7"), "PDF 1.7 for PDFs up to 1.7");
    qpdf_check(&output.pdf);
    let keys = catalog_keys(&output.pdf);
    for key in ["Names", "AF", "OutputIntents", "StructTreeRoot", "MarkInfo"] {
        assert!(!keys.iter().any(|found| found == key), "{key} in {keys:?}");
    }
    assert!(!contains(&output.pdf, "factur-x.xml"));
    assert!(!contains(&output.pdf, "pdfaid"));
    if let Some(text) = text(&output.pdf) {
        assert_eq!(text, ["Rechnung mit XML", "Archiv 1b"]);
    }

    // A PDF 2.0 input makes the merged PDF PDF 2.0.
    let output = Merge::new().add(invoice).add(modern).write().expect("merged");
    assert!(output.pdf.starts_with(b"%PDF-2.0"));
    qpdf_check(&output.pdf);
    if let Some(text) = text(&output.pdf) {
        assert_eq!(text, ["Rechnung mit XML", "Archiv 4"]);
    }
}

#[test]
fn leaves_out_links_tags_outlines_forms_and_signatures() {
    let html = "<!doctype html><html lang=de><title>Alles</title>\
        <h1>Kapitel</h1><p><a href='https://example.com/'>Link</a> <a href='#zwei'>intern</a></p>\
        <form><input name=kunde value=Muster></form>\
        <h2 id=zwei style='break-before: page'>Zwei</h2><div id=unterschrift style='height: 40px'>Unterschrift</div>";
    let tagged = render(Document::html(html).forms(true).accessible());
    let p12 = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/signing/rsa.p12"
    ))
    .expect("PKCS#12 file");
    let signature = Signature::pkcs12(&p12, "fagus-test-only")
        .expect("PKCS#12 file")
        .visible_on("unterschrift");
    let signed = render(Document::html(html).sign(signature));
    for pdf in [&tagged, &signed] {
        let keys = catalog_keys(pdf);
        assert!(keys.iter().any(|key| key == "AcroForm"), "{keys:?}");
        assert!(annotated(pdf));
    }
    assert!(catalog_keys(&tagged).iter().any(|key| key == "StructTreeRoot"));
    assert!(catalog_keys(&tagged).iter().any(|key| key == "Outlines"));
    assert!(contains(&tagged, "/StructParents"));
    assert!(contains(&signed, "/Sig"));

    let pdf = merged(&Merge::new().add(tagged).add(signed));
    assert_eq!(sizes(&pdf).len(), 4);
    assert!(!annotated(&pdf));
    let keys = catalog_keys(&pdf);
    for key in [
        "AcroForm",
        "StructTreeRoot",
        "Outlines",
        "Names",
        "Dests",
        "MarkInfo",
        "Perms",
    ] {
        assert!(!keys.iter().any(|found| found == key), "{key} in {keys:?}");
    }
    assert!(!contains(&pdf, "/Sig"));
    assert!(!contains(&pdf, "/StructParents"));
    // What the pages show stays, the signature's appearance aside, which is an annotation.
    if let Some(text) = text(&pdf) {
        assert!(
            text[0].contains("Kapitel") && text[0].contains("Link"),
            "{text:?}"
        );
        assert!(
            text[1].contains("Zwei") && text[1].contains("Unterschrift"),
            "{text:?}"
        );
    }
}

#[test]
fn merges_pdfs_of_other_programs() {
    // Written by hand (PDF 1.4), one with a cross-reference table that needs repair, and
    // Fagus's letterhead.
    let pdf = merged(
        &Merge::new()
            .add(fixture("pdf/shapes.pdf"))
            .add(fixture("pdf/repaired.pdf"))
            .add_pages(fixture("letterhead.pdf"), PageRanges::range(2, 2).expect("pages"))
            .add(turned()),
    );
    assert_eq!(sizes(&pdf).len(), 2 + 1 + 1 + 3);
    assert_eq!(sizes(&pdf)[..3], [(180.0, 80.0), (25.0, 50.0), (100.0, 100.0)]);
}

#[test]
fn writes_the_metadata_of_the_merge_and_the_same_bytes_each_time() {
    let first = render(pages("A4", &["Eins"]));
    let second = render(pages("A4", &["Zwei"]));
    let merge = Merge::new().add(first.clone()).add(second.clone());
    let once = merged(&merge);
    assert_eq!(once, merge.write().expect("merged").pdf);
    // Nothing of the inputs' metadata (they have titles), and no date without one.
    let metadata = Pdf::new(once.clone())
        .expect("a PDF hayro reads")
        .metadata()
        .clone();
    assert_eq!(metadata.title, None);
    assert_eq!(metadata.creation_date, None);
    assert_eq!(metadata.producer.as_deref(), Some(&b"Fagus"[..]));
    assert!(!contains(&once, "/CreationDate"));
    assert!(!contains(&once, "/DisplayDocTitle"));
    assert!(!contains(&once, "/Lang"));

    let merge = merge
        .title("Sammeldruck")
        .author("Buchhaltung")
        .author("Fagus")
        .language("de-DE")
        .created(CREATED);
    let described = merged(&merge);
    assert_eq!(described, merge.write().expect("merged").pdf);
    let pdf = Pdf::new(described).expect("a PDF hayro reads");
    let metadata = pdf.metadata();
    assert_eq!(metadata.title.as_deref(), Some(&b"Sammeldruck"[..]));
    assert_eq!(metadata.author.as_deref(), Some(&b"Buchhaltung, Fagus"[..]));
    assert!(metadata.creation_date.is_some());
    let catalog: Dict<'_> = pdf.xref().get(pdf.xref().root_id()).expect("a catalog");
    assert_eq!(
        catalog
            .get::<Dict<'_>>(b"ViewerPreferences")
            .and_then(|preferences| preferences.get::<bool>(b"DisplayDocTitle")),
        Some(true)
    );
    assert!(catalog.get::<Name<'_>>(b"PageMode").is_none());
    assert_eq!(
        catalog
            .get::<hayro_syntax::object::String<'_>>(b"Lang")
            .map(|language| language.as_ref().to_vec()),
        Some(b"de-DE".to_vec())
    );
}

#[test]
fn leaves_rendered_pdfs_as_they_were() {
    // A render does not change for the merge: the same bytes before and after one.
    let document = pages("A4", &["Rechnung"]);
    let before = render(document.clone());
    let _ = fagus::merge([before.clone(), before.clone()]).expect("merged");
    assert_eq!(render(document), before);
}

#[test]
fn says_which_pdf_it_cannot_merge_and_why() {
    let good = render(pages("A4", &["Eins", "Zwei"]));
    let error = |merge: Merge| match merge.write() {
        Err(Error::Pdf(error)) => error,
        Err(error) => panic!("another error: {error}"),
        Ok(_) => panic!("merged"),
    };

    assert!(matches!(error(Merge::new()), PdfError::NothingToMerge));
    assert_eq!(
        fagus::merge(Vec::<Vec<u8>>::new())
            .expect_err("nothing")
            .to_string(),
        "there are no PDF files to merge"
    );

    let not_pdf = error(Merge::new().add(good.clone()).add(b"<html>".to_vec()));
    assert!(
        matches!(not_pdf, PdfError::Unreadable { input: 1, .. }),
        "{not_pdf:?}"
    );
    assert_eq!(
        not_pdf.to_string(),
        "the PDF at index 1 cannot be read: it is not a PDF file (it has no `%PDF-` header)"
    );
    let broken = error(Merge::new().add(b"%PDF-1.7\nnothing else".to_vec()));
    assert!(
        matches!(broken, PdfError::Unreadable { input: 0, .. }),
        "{broken:?}"
    );
    // Cut off in the middle: hayro-syntax repairs what it can, the rest is refused, never a
    // panic.
    for length in (0..good.len()).step_by(good.len() / 40 + 1) {
        match Merge::new().add(good[..length].to_vec()).write() {
            Ok(output) => assert!(output.pages <= 2),
            Err(Error::Pdf(PdfError::Unreadable { input: 0, .. })) => {}
            Err(error) => panic!("cut at {length}: {error}"),
        }
    }

    // With a password to open it, and with one that only restricts it.
    for name in ["pdf/locked.pdf", "pdf/restricted.pdf"] {
        let encrypted = error(Merge::new().add(good.clone()).add(fixture(name)));
        assert!(
            matches!(encrypted, PdfError::Encrypted { input: 1 }),
            "{name}: {encrypted:?}"
        );
        assert_eq!(
            encrypted.to_string(),
            "the PDF at index 1 is encrypted; only PDFs without encryption can be merged"
        );
    }
    let owner_only = engine()
        .render(
            &pages("A4", &["Geschützt"])
                .encrypt(Encryption::new().owner_password("eigentümer").permissions([])),
        )
        .expect("rendered")
        .pdf;
    assert!(matches!(
        error(Merge::new().add(owner_only)),
        PdfError::Encrypted { input: 0 }
    ));

    // A key longer than the revision of its encryption allows, which hayro-syntax panics on.
    let tree = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
    let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>";
    let zeros = "0".repeat(64);
    let encrypt = format!("<< /Filter /Standard /V 2 /R 3 /Length 256 /O <{zeros}> /U <{zeros}> /P -4 >>");
    let id = format!(" /Encrypt 4 0 R /ID [<{zeros}> <{zeros}>]");
    let long_key = handmade_with(&["<< /Type /Catalog /Pages 2 0 R >>", tree, page, &encrypt], &id);
    let refused = error(Merge::new().add(long_key));
    assert!(
        matches!(
            refused,
            PdfError::Unreadable { input: 0, .. } | PdfError::Encrypted { input: 0 }
        ),
        "{refused:?}"
    );

    // An array whose items hayro-syntax cannot read, which it panics on (found by the fuzz
    // target `merge`).
    assert_eq!(
        error(Merge::new().add(fixture("pdf/unreadable-array.pdf"))).to_string(),
        "the PDF at index 0 cannot be read: page 1 refers to objects that cannot be read or do not exist"
    );

    let missing = error(Merge::new().add_pages(good.clone(), "1,3".parse().expect("pages")));
    assert!(matches!(
        missing,
        PdfError::NoPage {
            input: 0,
            page: 3,
            pages: 2
        }
    ));
    assert_eq!(missing.to_string(), "the PDF at index 0 has 2 pages, not page 3");
    let single = render(pages("A4", &["Eins"]));
    assert_eq!(
        error(
            Merge::new()
                .add(good)
                .add_pages(single, "2-".parse().expect("pages"))
        )
        .to_string(),
        "the PDF at index 1 has 1 page, not page 2"
    );

    let invalid = "1-x".parse::<PageRanges>().expect_err("invalid");
    assert_eq!(
        invalid.to_string(),
        "invalid pages `1-x`: expected page numbers and ranges like `1-3,5,8-`"
    );
}

#[test]
fn ends_a_merge_whose_budget_runs_out() {
    let pdf = render(pages("A4", &["Eins"]));
    let result = Merge::new()
        .add(pdf.clone())
        .add(pdf)
        .limits(Limits::new().memory(Some(1024)))
        .write();
    assert!(
        matches!(result, Err(Error::MemoryBudget { budget: 1024, .. })),
        "{result:?}"
    );
}

/// A page tree of `levels` nodes one below the other, each with resources, the last with a page;
/// with each node listing the next twice if `doubled` (2^`levels` pages).
fn page_tree(levels: usize, doubled: bool) -> Vec<u8> {
    let mut objects = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_owned()];
    for level in 0..levels {
        let next = level + 3;
        let kids = if doubled {
            format!("{next} 0 R {next} 0 R")
        } else {
            format!("{next} 0 R")
        };
        objects.push(format!(
            "<< /Type /Pages /Kids [{kids}] /Count 1 /Resources << /Font << >> >> >>"
        ));
    }
    objects.push("<< /Type /Page /MediaBox [0 0 100 100] >>".to_owned());
    handmade(&objects.iter().map(String::as_str).collect::<Vec<_>>())
}

#[test]
fn refuses_page_trees_that_loop_or_nest_too_deeply() {
    // hayro-syntax resolves the page tree as it opens a PDF, recursively and without noticing a
    // node that is its own kid through an object stream: page-tree-loop.pdf (390 bytes) made it
    // take 7.6 GB and overflow the stack; page-tree-loop-fuzz.pdf is what the fuzz target `merge`
    // found (6.4 GB).
    let page_tree_error = "the PDF at index 0 cannot be read: its page tree is nested too deeply or \
                           has too many pages";
    for name in ["pdf/page-tree-loop.pdf", "pdf/page-tree-loop-fuzz.pdf"] {
        let pdf = std::sync::Arc::new(fixture(name));
        let merge = Merge::new()
            .add(std::sync::Arc::clone(&pdf))
            .add_pages(pdf, "2,1".parse().expect("pages"))
            .limits(Limits::new().memory(Some(1 << 30)));
        for merge in [merge.clone(), merge.keep_links(true).keep_tags(true)] {
            let error = merge.write().expect_err("refused");
            assert_eq!(error.to_string(), page_tree_error, "{name}");
        }
    }
    // A thousand levels, each node another object.
    let error = Merge::new()
        .add(page_tree(1000, false))
        .write()
        .expect_err("refused");
    assert_eq!(error.to_string(), page_tree_error);
    // Each node twice the kid of the one above it: 2^40 pages from 42 objects.
    let result = Merge::new()
        .add(page_tree(40, true))
        .limits(Limits::new().memory(Some(64 << 20)))
        .write();
    assert!(
        matches!(result, Err(Error::MemoryBudget { budget, .. }) if budget == 64 << 20),
        "{result:?}"
    );
    // Page trees as deep as files have them are read, and twice the same kid is two pages.
    let output = Merge::new().add(page_tree(24, false)).write().expect("merged");
    assert_eq!(output.pages, 1);
    let output = Merge::new().add(page_tree(3, true)).write().expect("merged");
    assert_eq!(output.pages, 8);
}

/// A PDF another program could have written, with links: on its first page (turned) to a web
/// address, to the second page by a named destination of the name tree, to the third by a named
/// destination of the catalog's `/Dests` through a `GoTo` action, a script and a comment; on the
/// second page back to the first.
fn linked() -> Vec<u8> {
    handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /Names << /Dests << /Names [(zwei) [4 0 R /Fit]] >> >> \
         /Dests << /drei 10 0 R >> >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 /MediaBox [0 0 200 300] \
         /Resources << /Font << /F1 13 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 14 0 R /Rotate 90 /CropBox [10 20 190 280] \
         /Annots [6 0 R 7 0 R 8 0 R 9 0 R 11 0 R] >>",
        "<< /Type /Page /Parent 2 0 R /Contents 15 0 R /Annots [12 0 R] /Tabs /S >>",
        "<< /Type /Page /Parent 2 0 R /Contents 16 0 R >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 20 100 40] /Border [0 0 1] /C [1 0 0] \
         /Contents (Beispiel) /A << /S /URI /URI (https://example.com/\\(1\\)) >> >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 50 100 70] /Dest (zwei) >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 80 100 100.5] /A << /S /GoTo /D /drei >> >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 110 100 130] /A << /S /JavaScript /JS (app.alert\\(1\\)) >> >>",
        "[5 0 R /XYZ 10 20 null]",
        "<< /Type /Annot /Subtype /Text /Rect [20 140 40 160] /Contents (Notiz) >>",
        "<< /Type /Annot /Subtype /Link /Rect [30 30 60 60] /Dest [3 0 R /FitH 100] >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        &text_stream("Erste Seite"),
        &text_stream("Zweite Seite"),
        &text_stream("Dritte Seite"),
    ])
}

/// The link annotations of each page of `pdf`: their rectangle and where they lead, to a URI
/// (`uri:…`) or a page (`page N /View …`, from 1).
fn links(pdf: &[u8]) -> Vec<Vec<(Vec<f32>, String)>> {
    let pdf = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    let numbers: Vec<_> = pdf
        .pages()
        .iter()
        .map(|page| page.raw().obj_id().expect("a page object"))
        .collect();
    let page_of = |item: Option<MaybeRef<Object<'_>>>| -> String {
        match item {
            Some(MaybeRef::Ref(reference)) => {
                let id: hayro_syntax::object::ObjectIdentifier = reference.into();
                match numbers.iter().position(|number| *number == id) {
                    Some(index) => format!("page {}", index + 1),
                    None => "another object".to_owned(),
                }
            }
            _ => "no page".to_owned(),
        }
    };
    pdf.pages()
        .iter()
        .map(|page| {
            let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
                return Vec::new();
            };
            annots
                .iter::<Dict<'_>>()
                .map(|annot| {
                    assert_eq!(annot.get::<Name<'_>>(b"Subtype").as_deref(), Some(&b"Link"[..]));
                    // Fagus does not name the page of an annotation; the merge does.
                    if let Some(own) = annot.get_ref(b"P") {
                        assert_eq!(Some(own.into()), page.raw().obj_id(), "the annotation's page");
                    }
                    let rect: Vec<f32> = annot.get::<Vec<f32>>(b"Rect").expect("a rectangle");
                    let target = if let Some(action) = annot.get::<Dict<'_>>(b"A") {
                        let uri = action
                            .get::<hayro_syntax::object::String<'_>>(b"URI")
                            .expect("a URI");
                        format!("uri:{}", String::from_utf8_lossy(uri.as_bytes()))
                    } else {
                        let dest = annot.get::<Array<'_>>(b"Dest").expect("a destination");
                        let mut items = dest.raw_iter();
                        let mut target = page_of(items.next());
                        for item in items {
                            match item {
                                MaybeRef::NotRef(Object::Name(name)) => {
                                    let _ = write!(target, " /{}", name.as_str());
                                }
                                MaybeRef::NotRef(Object::Number(number)) => {
                                    let _ = write!(target, " {}", number.as_f64());
                                }
                                MaybeRef::NotRef(Object::Null(_)) => target.push_str(" null"),
                                _ => target.push_str(" ?"),
                            }
                        }
                        target
                    };
                    (rect, target)
                })
                .collect()
        })
        .collect()
}

#[test]
fn keeps_links_to_web_addresses_and_to_pages_it_takes() {
    let pdf = merged(&Merge::new().add(linked()).keep_links(true));
    let uri = (
        vec![20.0, 20.0, 100.0, 40.0],
        "uri:https://example.com/(1)".to_owned(),
    );
    let second = (vec![20.0, 50.0, 100.0, 70.0], "page 2 /Fit".to_owned());
    let third = (
        vec![20.0, 80.0, 100.0, 100.5],
        "page 3 /XYZ 10 20 null".to_owned(),
    );
    let back = |page: usize| (vec![30.0, 30.0, 60.0, 60.0], format!("page {page} /FitH 100"));
    // The script and the comment are left out; the rectangles stay, on a turned and cropped page
    // too, since the pages keep their boxes and rotation.
    assert_eq!(
        links(&pdf),
        [
            vec![uri.clone(), second.clone(), third.clone()],
            vec![back(1)],
            vec![]
        ]
    );
    assert_eq!(boxes(&pdf), boxes(&linked()));
    let document = Pdf::new(pdf.clone()).expect("a PDF hayro reads");
    let annot = document.pages()[0]
        .raw()
        .get::<Array<'_>>(b"Annots")
        .and_then(|annots| annots.iter::<Dict<'_>>().next())
        .expect("the first link");
    assert_eq!(annot.get::<Vec<f32>>(b"Border"), Some(vec![0.0, 0.0, 1.0]));
    assert_eq!(annot.get::<Vec<f32>>(b"C"), Some(vec![1.0, 0.0, 0.0]));
    assert_eq!(
        annot
            .get::<hayro_syntax::object::String<'_>>(b"Contents")
            .map(|contents| contents.as_bytes().to_vec()),
        Some(b"Beispiel".to_vec())
    );
    assert_eq!(
        document.pages()[1].raw().get::<Name<'_>>(b"Tabs").as_deref(),
        Some(&b"S"[..])
    );

    // A link to a page the merge leaves out is left out; the others lead to where the page is
    // now: the first time the merged PDF has it from the same input.
    let pdf = merged(
        &Merge::new()
            .add_pages(linked(), "2,1".parse().expect("pages"))
            .add_pages(linked(), "3,1-2,1".parse().expect("pages"))
            .keep_links(true),
    );
    assert_eq!(
        links(&pdf),
        [
            vec![back(2)],
            vec![uri.clone(), (second.0.clone(), "page 1 /Fit".to_owned())],
            vec![],
            vec![
                uri.clone(),
                (second.0.clone(), "page 5 /Fit".to_owned()),
                (third.0.clone(), "page 3 /XYZ 10 20 null".to_owned())
            ],
            vec![back(4)],
            vec![
                uri,
                (second.0, "page 5 /Fit".to_owned()),
                (third.0, "page 3 /XYZ 10 20 null".to_owned())
            ],
        ]
    );

    // Not asked to, and without tags to keep, the merge keeps neither.
    assert!(!annotated(&merged(&Merge::new().add(linked()))));
    let pdf = merged(&Merge::new().add(linked()).keep_tags(true));
    assert!(!annotated(&pdf));
    assert!(!catalog_keys(&pdf).iter().any(|key| key == "StructTreeRoot"));
}

/// The object an item of an array or dictionary of `pdf` is or refers to.
fn resolve_in<'a>(pdf: &'a Pdf, item: &MaybeRef<Object<'a>>) -> Option<Object<'a>> {
    match item {
        MaybeRef::Ref(reference) => pdf.xref().get::<Object<'_>>((*reference).into()),
        MaybeRef::NotRef(object) => Some(object.clone()),
    }
}

/// The kids of a structure element.
fn kids_of<'a>(element: &Dict<'a>) -> Vec<Object<'a>> {
    match element.get::<Object<'_>>(b"K") {
        Some(Object::Array(array)) => array.iter::<Object<'_>>().collect(),
        Some(object) => vec![object],
        None => Vec::new(),
    }
}

/// Checks the structure tree of `pdf`: every element's `/P` is its parent, and the parent tree
/// leads from each marked content of the pages and from each link to the element that has it.
/// The types of the elements depth first, indented by their depth, with their language.
fn structure(pdf: &[u8]) -> Vec<String> {
    fn walk(
        pdf: &Pdf,
        element: &Dict<'_>,
        parent: Option<hayro_syntax::object::ObjectIdentifier>,
        depth: usize,
        out: &mut Vec<String>,
    ) {
        let own = element.obj_id();
        if let Some(parent) = parent {
            assert_eq!(element.get_ref(b"P").map(Into::into), Some(parent), "the parent");
        }
        let role = element.get::<Name<'_>>(b"S").expect("a type");
        let mut line = format!("{}{}", "  ".repeat(depth), role.as_str());
        if let Some(language) = element.get::<hayro_syntax::object::String<'_>>(b"Lang") {
            let _ = write!(line, " ({})", String::from_utf8_lossy(language.as_bytes()));
        }
        out.push(line);
        let kids: Vec<MaybeRef<Object<'_>>> = match element.get_raw::<Object<'_>>(b"K") {
            Some(MaybeRef::NotRef(Object::Array(array))) => array.raw_iter().collect(),
            Some(item) => vec![item],
            None => Vec::new(),
        };
        for kid in kids {
            if let MaybeRef::Ref(reference) = kid
                && let Some(kid) = pdf.xref().get::<Dict<'_>>(reference.into())
                && kid.contains_key(b"S")
            {
                walk(pdf, &kid, own, depth + 1, out);
            }
        }
    }
    let document = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    let catalog: Dict<'_> = document.xref().get(document.xref().root_id()).expect("a catalog");
    let root = catalog
        .get::<Dict<'_>>(b"StructTreeRoot")
        .expect("a structure tree");
    let mut out = Vec::new();
    for kid in root.get::<Array<'_>>(b"K").map_or_else(
        || root.get::<Dict<'_>>(b"K").into_iter().collect::<Vec<_>>(),
        |kids| kids.iter::<Dict<'_>>().collect(),
    ) {
        walk(&document, &kid, None, 0, &mut out);
    }

    // The parent tree, flat as Fagus writes it.
    let nums = root
        .get::<Dict<'_>>(b"ParentTree")
        .and_then(|tree| tree.get::<Array<'_>>(b"Nums"))
        .expect("a parent tree");
    let mut items = nums.raw_iter();
    let mut parents = std::collections::HashMap::new();
    while let (Some(MaybeRef::NotRef(Object::Number(key))), Some(value)) = (items.next(), items.next()) {
        parents.insert(key.as_i64(), value);
    }
    for (index, page) in document.pages().iter().enumerate() {
        let content = page.page_stream().unwrap_or_default();
        let text = String::from_utf8_lossy(content);
        let mcids: Vec<i64> = text
            .match_indices("/MCID ")
            .map(|(at, _)| {
                text[at + 6..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .expect("an MCID")
            })
            .collect();
        let page_id = page.raw().obj_id();
        if !mcids.is_empty() {
            let key = page
                .raw()
                .get::<i64>(b"StructParents")
                .expect("the key of the page");
            let Some(Object::Array(array)) = parents.get(&key).and_then(|item| resolve_in(&document, item))
            else {
                panic!("no parent tree entry for page {}", index + 1);
            };
            let array: Vec<MaybeRef<Object<'_>>> = array.raw_iter().collect();
            for mcid in mcids {
                let element = array
                    .get(usize::try_from(mcid).expect("an MCID"))
                    .and_then(|item| resolve_in(&document, item))
                    .and_then(Object::into_dict)
                    .unwrap_or_else(|| panic!("page {}: no element for MCID {mcid}", index + 1));
                let own_page = element.get_ref(b"Pg").map(Into::into);
                let found = kids_of(&element).iter().any(|kid| match kid {
                    Object::Number(number) => number.as_i64() == mcid && own_page == page_id,
                    Object::Dict(mcr) => {
                        mcr.get::<i64>(b"MCID") == Some(mcid)
                            && mcr.get_ref(b"Pg").map(Into::into).or(own_page) == page_id
                    }
                    _ => false,
                });
                assert!(
                    found,
                    "page {}: the element of MCID {mcid} does not have it",
                    index + 1
                );
            }
        }
        for item in page
            .raw()
            .get::<Array<'_>>(b"Annots")
            .map(|annots| annots.raw_iter().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            let annot_id: Option<hayro_syntax::object::ObjectIdentifier> = item.as_obj_ref().map(Into::into);
            let annot = resolve_in(&document, &item)
                .and_then(Object::into_dict)
                .expect("an annotation");
            let key = annot.get::<i64>(b"StructParent").expect("the key of a link");
            let element = parents
                .get(&key)
                .and_then(|item| resolve_in(&document, item))
                .and_then(Object::into_dict)
                .expect("the element of a link");
            let found = kids_of(&element).iter().any(|kid| match kid {
                Object::Dict(objr) => {
                    objr.get_ref(b"Obj").map(Into::into) == annot_id
                        && objr.get_ref(b"Pg").map(Into::into) == page_id
                }
                _ => false,
            });
            assert!(
                found,
                "page {}: the element of a link does not have it",
                index + 1
            );
        }
    }
    out
}

/// Whether the XMP metadata of `pdf` declares PDF/UA-1.
fn declares_pdf_ua(pdf: &[u8]) -> bool {
    contains(pdf, "<pdfuaid:part>1</pdfuaid:part>")
}

/// Checks `pdf` against PDF/UA-1 with veraPDF, if the environment variable `VERAPDF` names it.
fn verapdf_ua1(pdf: &[u8]) {
    let Some(verapdf) = std::env::var_os("VERAPDF") else {
        eprintln!("VERAPDF is not set; the merged PDF/UA files are not checked with veraPDF");
        return;
    };
    let file = Temporary::new(pdf);
    let output = Command::new(verapdf)
        .args(["-f", "ua1", "--format", "text", "-v"])
        .arg(&file.0)
        .output()
        .expect("veraPDF runs");
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(report.starts_with("PASS "), "veraPDF: {report}");
}

/// A letter as PDF/UA-1: a heading and a paragraph with a link to a web address and one to its
/// second page, which has a link back.
fn letter(title: &str, language: &str) -> Vec<u8> {
    let html = format!(
        "<!doctype html><html lang={language}><title>{title}</title>\
         <h1>{title}</h1><p>Siehe <a href='https://example.com/'>Beispiel</a> und <a href='#zwei'>Seite zwei</a>.</p>\
         <ul><li>Eins</li><li>Zwei</li></ul>\
         <h2 id=zwei style='break-before: page'>Zwei</h2><p>Zurück <a href='#top'>nach oben</a>.</p>"
    );
    render(Document::html(html).accessible())
}

#[test]
fn keeps_the_tags_of_pdf_ua_files_as_pdf_ua() {
    let first = letter("Brief A", "de");
    let second = letter("Letter B", "en");
    assert!(declares_pdf_ua(&first));
    let original = structure(&first);
    assert_eq!(original[0], "Document (de)");

    // One PDF, whole: its Document becomes the Part of the merged PDF's Document.
    let merge = Merge::new()
        .add(first.clone())
        .keep_links(true)
        .keep_tags(true)
        .title("Sammeldruck");
    let pdf = merged(&merge);
    let tree = structure(&pdf);
    assert_eq!(tree[0], "Document");
    assert_eq!(tree[1], "  Part (de)");
    let indented: Vec<String> = original[1..].iter().map(|line| format!("  {line}")).collect();
    assert_eq!(tree[2..], indented[..]);
    assert!(declares_pdf_ua(&pdf));
    let keys = catalog_keys(&pdf);
    for key in ["StructTreeRoot", "MarkInfo", "Lang", "ViewerPreferences"] {
        assert!(keys.iter().any(|found| found == key), "{key} in {keys:?}");
    }
    assert_eq!(links(&pdf), links(&first));
    verapdf_ua1(&pdf);

    // Pages out of order and twice, of PDFs in two languages: each run of pages of an input up
    // to a page it takes again is a Part, with the elements of its pages only.
    let merge = Merge::new()
        .add_pages(first.clone(), "2,1".parse().expect("pages"))
        .add_pages(second.clone(), "2".parse().expect("pages"))
        .add_pages(first.clone(), "1-2,1".parse().expect("pages"))
        .keep_links(true)
        .keep_tags(true)
        .title("Sammeldruck")
        .language("de");
    let pdf = merged(&merge);
    let tree = structure(&pdf);
    let parts: Vec<&String> = tree.iter().filter(|line| line.starts_with("  Part")).collect();
    assert_eq!(
        parts,
        ["  Part (de)", "  Part (en)", "  Part (de)", "  Part (de)"]
    );
    // The second PDF's second page has the h2 and its paragraph, not the list; the h1 of the
    // first page stays, empty, so that the headings go on in order.
    let second_part: Vec<&str> = tree
        .iter()
        .skip_while(|line| *line != "  Part (en)")
        .skip(1)
        .take_while(|line| !line.starts_with("  Part"))
        .map(|line| line.trim())
        .collect();
    assert_eq!(second_part, ["H1", "H2", "P", "Link"]);
    assert!(declares_pdf_ua(&pdf));
    verapdf_ua1(&pdf);

    // Without the links, the link elements stay, without their annotations.
    let pdf = merged(
        &Merge::new()
            .add(first.clone())
            .add(second.clone())
            .keep_tags(true)
            .title("Sammeldruck")
            .language("de"),
    );
    assert!(!annotated(&pdf));
    assert!(structure(&pdf).iter().any(|line| line.trim() == "Link"));
    verapdf_ua1(&pdf);

    // PDF/UA-1 needs a title, and a language where the PDFs do not share one.
    let error = |merge: Merge| match merge.write() {
        Err(Error::Pdf(error)) => error.to_string(),
        Err(error) => panic!("another error: {error}"),
        Ok(_) => panic!("merged"),
    };
    assert_eq!(
        error(Merge::new().add(first.clone()).keep_tags(true)),
        "the document does not meet PDF/UA-1: the merged PDF of PDF/UA-1 files that keeps their tags needs a title"
    );
    assert_eq!(
        error(
            Merge::new()
                .add(first.clone())
                .add(second.clone())
                .keep_tags(true)
                .title("Sammeldruck")
        ),
        "the document does not meet PDF/UA-1: the merged PDF of PDF/UA-1 files that keeps their tags needs a language, as the files do not share one"
    );
    // Two in the same language give it to the merged PDF.
    let pdf = merged(
        &Merge::new()
            .add(first.clone())
            .add(letter("Brief C", "de"))
            .keep_tags(true)
            .title("Sammeldruck"),
    );
    let document = Pdf::new(pdf.clone()).expect("a PDF hayro reads");
    let catalog: Dict<'_> = document.xref().get(document.xref().root_id()).expect("a catalog");
    assert_eq!(
        catalog
            .get::<hayro_syntax::object::String<'_>>(b"Lang")
            .map(|language| language.as_bytes().to_vec()),
        Some(b"de".to_vec())
    );
    verapdf_ua1(&pdf);
}

#[test]
fn keeps_the_tags_of_tagged_files_without_declaring_pdf_ua() {
    // Tagged (the default) but not PDF/UA, and a PDF without tags: the merged PDF has the tags
    // there are, needs no title, and declares nothing.
    let tagged = render(Document::html(
        "<!doctype html><html lang=de><title>T</title><h1>Getaggt</h1><table><tr><th>A<td>1</table>",
    ));
    let pdf = merged(&Merge::new().add(tagged.clone()).add(turned()).keep_tags(true));
    assert!(!declares_pdf_ua(&pdf));
    let tree = structure(&pdf);
    assert_eq!(tree[..2], ["Document", "  Part (de)"]);
    assert!(tree.iter().any(|line| line.trim() == "TH"), "{tree:?}");
    // The PDF/UA file among them does not make the merged PDF PDF/UA.
    let pdf = merged(
        &Merge::new()
            .add(tagged)
            .add(letter("Brief A", "de"))
            .keep_tags(true),
    );
    assert!(!declares_pdf_ua(&pdf));
    assert_eq!(
        structure(&pdf)
            .iter()
            .filter(|line| line.starts_with("  Part"))
            .count(),
        2
    );
}

/// A tagged PDF another program could have written: two elements at the top of its structure
/// tree, of types its role map maps (`Absatz` to `role`), one with content on both pages and an
/// ID, the other with a link, marked content in a form `XObject`, an element that refers back to
/// it and an empty one.
fn foreign_tagged(role: &str) -> Vec<u8> {
    let content = |text: &str, tags: &[(&str, u32)]| {
        let mut content = String::new();
        for (index, (tag, mcid)) in tags.iter().enumerate() {
            let _ = write!(
                content,
                "/{tag} <</MCID {mcid}>> BDC BT /F1 12 Tf 20 {} Td ({text}) Tj ET EMC ",
                200 - 30 * index
            );
        }
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
    };
    handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R /Lang (fr) /MarkInfo << /Marked true >> >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] \
         /Resources << /Font << /F1 5 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 9 0 R /StructParents 0 /Annots [12 0 R] /Tabs /S >>",
        "<< /Type /Page /Parent 2 0 R /Contents 10 0 R /StructParents 1 >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        &format!("<< /Type /StructTreeRoot /K [7 0 R 8 0 R] /RoleMap << /Absatz /{role} /Kasten /Div >> >>"),
        "<< /Type /StructElem /S /Absatz /P 6 0 R /Pg 3 0 R /ID (absatz) \
         /A << /O /Layout /Placement /Block >> /K [0 << /Type /MCR /Pg 4 0 R /MCID 0 >>] >>",
        "<< /Type /StructElem /S /Kasten /P 6 0 R /Pg 3 0 R \
         /K [1 << /Type /OBJR /Obj 12 0 R >> 11 0 R 13 0 R << /Type /MCR /Stm 14 0 R /MCID 0 >>] >>",
        &content("Erste Seite", &[("P", 0), ("Span", 1)]),
        &content("Zweite Seite", &[("P", 0)]),
        "<< /Type /StructElem /S /Span /P 8 0 R /K 8 0 R >>",
        "<< /Type /Annot /Subtype /Link /Rect [20 160 100 180] /Contents (Beispiel) \
         /StructParent 2 /A << /S /URI /URI (https://example.com/) >> >>",
        "<< /Type /StructElem /S /Span /P 8 0 R /K [] >>",
        "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 0 >>\nstream\n\nendstream",
    ])
}

#[test]
fn keeps_the_tags_of_pdfs_of_other_programs() {
    let pdf = merged(
        &Merge::new()
            .add(foreign_tagged("P"))
            .add(foreign_tagged("H1"))
            .keep_links(true)
            .keep_tags(true),
    );
    // The elements at the top go into a Part with the PDF's language; the second PDF maps
    // `Absatz` otherwise, so its elements become what it maps them to. The element that refers
    // back to its parent stays empty, as does the empty one; the marked content in the form
    // `XObject` is left out.
    assert_eq!(
        structure(&pdf),
        [
            "Document",
            "  Part (fr)",
            "    Absatz",
            "    Kasten",
            "      Span",
            "      Span",
            "  Part (fr)",
            "    H1",
            "    Kasten",
            "      Span",
            "      Span",
        ]
    );
    assert!(contains(&pdf, "/RoleMap /Absatz /P /Kasten /Div"));
    assert!(contains(&pdf, "(absatz)") && contains(&pdf, "(absatz-2)"));
    assert!(contains(&pdf, "/Placement /Block"));
    assert_eq!(links(&pdf)[0].len(), 1);
    assert_eq!(links(&pdf)[2].len(), 1);
    assert!(!declares_pdf_ua(&pdf));

    // Only the second page: the element with content on the first page only is left out.
    let pdf = merged(
        &Merge::new()
            .add_pages(foreign_tagged("P"), "2".parse().expect("pages"))
            .keep_tags(true),
    );
    assert_eq!(structure(&pdf), ["Document", "  Part (fr)", "    Absatz"]);
}

/// A tagged PDF of one page with the marked content `mcids`, whose structure tree root has the
/// kids `kids` and the role map `roles`, with the annotations `annots` and the objects `extra`
/// from number 8 on; with `ua`, its XMP metadata declares PDF/UA-1, and without `tree` it has no
/// structure tree.
fn one_page_tagged(
    kids: &str,
    roles: &str,
    annots: &str,
    mcids: &[usize],
    extra: &[&str],
    ua: bool,
    tree: bool,
) -> Vec<u8> {
    let mut content = String::new();
    for mcid in mcids {
        let _ = write!(
            content,
            "/P <</MCID {mcid}>> BDC BT /F1 12 Tf 20 {} Td (Text) Tj ET EMC ",
            20 + 5 * mcid
        );
    }
    let xmp = if ua {
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
         <rdf:Description rdf:about=\"\" xmlns:pdfuaid=\"http://www.aiim.org/pdfua/ns/id/\"><pdfuaid:part>1</pdfuaid:part>\
         </rdf:Description></rdf:RDF></x:xmpmeta>"
    } else {
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>"
    };
    let catalog = format!(
        "<< /Type /Catalog /Pages 2 0 R /Lang (de) /Metadata 7 0 R /MarkInfo << /Marked true >>{} >>",
        if tree { " /StructTreeRoot 6 0 R" } else { "" }
    );
    let mut objects = vec![
        catalog,
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 300] >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Resources << /Font << /F1 4 0 R >> >> /Annots [{annots}] /Tabs /S >>"
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Type /StructTreeRoot /K [{kids}] /RoleMap << {roles} >> >>"),
        format!(
            "<< /Type /Metadata /Subtype /XML /Length {} >>\nstream\n{xmp}\nendstream",
            xmp.len()
        ),
    ];
    objects.extend(extra.iter().map(|object| (*object).to_owned()));
    handmade(&objects.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The kids of the elements of type `role` in the structure tree of `pdf`: MCIDs as numbers,
/// other kids as `-1`.
fn kids_of_type(pdf: &[u8], role: &str) -> Vec<Vec<i64>> {
    let document = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
    document
        .objects()
        .into_iter()
        .filter_map(Object::into_dict)
        .filter(|dict| {
            dict.get::<Name<'_>>(b"Type").as_deref() == Some(&b"StructElem"[..])
                && dict.get::<Name<'_>>(b"S").as_deref() == Some(role.as_bytes())
        })
        .map(|element| {
            kids_of(&element)
                .iter()
                .map(|kid| match kid {
                    Object::Number(mcid) => mcid.as_i64(),
                    _ => -1,
                })
                .collect()
        })
        .collect()
}

#[test]
fn copes_with_odd_structure_trees() {
    // Elements without a type (`/S /`), with kids and without, a role map to the empty name,
    // marked content and a link that two elements claim, and a link whose rectangle has
    // indirect numbers.
    let odd = one_page_tagged(
        "8 0 R 9 0 R 10 0 R 11 0 R 15 0 R",
        "/Leer /",
        "12 0 R",
        &[0, 3, 4],
        &[
            "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K [0 << /Type /OBJR /Obj 12 0 R >>] >>",
            "<< /Type /StructElem /S / /P 6 0 R /K [] >>",
            "<< /Type /StructElem /S / /P 6 0 R /Pg 3 0 R /K [1 2] >>",
            "<< /Type /StructElem /S /Span /P 6 0 R /Pg 3 0 R /K [0 << /Type /OBJR /Obj 12 0 R >> 3] >>",
            "<< /Type /Annot /Subtype /Link /Rect [13 0 R 14 0 R 100 40] /A << /S /URI /URI (https://example.com/) >> >>",
            "20",
            "20.5",
            "<< /Type /StructElem /S /Leer /P 6 0 R /Pg 3 0 R /K [4] >>",
        ],
        false,
        true,
    );
    let other = one_page_tagged(
        "8 0 R",
        "/Leer /P",
        "",
        &[0],
        &["<< /Type /StructElem /S /Leer /P 6 0 R /Pg 3 0 R /K [0] >>"],
        false,
        true,
    );
    for (first, second) in [(&odd, &other), (&other, &odd)] {
        let pdf = merged(
            &Merge::new()
                .add(first.clone())
                .add(second.clone())
                .keep_links(true)
                .keep_tags(true),
        );
        // The elements without a type are left out, the role map to the empty name is not
        // taken; the first element that claims marked content or a link has it.
        let tree = structure(&pdf);
        let odd_part: Vec<&str> = tree
            .iter()
            .skip_while(|line| line.as_str() != "    P")
            .take(3)
            .map(|line| line.trim())
            .collect();
        assert_eq!(odd_part, ["P", "Span", "Leer"], "{tree:?}");
        assert!(contains(&pdf, "/RoleMap /Leer /P"));
        assert_eq!(kids_of_type(&pdf, "P"), [vec![0, -1]]);
        assert_eq!(kids_of_type(&pdf, "Span"), [vec![3]]);
        let links = links(&pdf);
        let page = usize::from(first != &odd);
        assert_eq!(
            links[page],
            [(
                vec![20.0, 20.5, 100.0, 40.0],
                "uri:https://example.com/".to_owned()
            )]
        );
    }
}

#[test]
fn makes_ids_unique_and_values_small_in_linear_time() {
    // One ID on thousands of elements, and an attribute that refers to one large string again
    // and again: the IDs get the next free number, and a value is no larger than a mebibyte.
    let count = 2000;
    // Object 8 is the string, 9 the figure, 10 on the spans.
    let mut extra = vec![
        format!("({})", "x".repeat(2 << 20)),
        format!(
            "<< /Type /StructElem /S /Figure /P 6 0 R /Pg 3 0 R /Alt (Bild) /A [{}] /K [{count}] >>",
            "8 0 R ".repeat(255)
        ),
    ];
    for index in 0..count {
        extra.push(format!(
            "<< /Type /StructElem /S /Span /P 6 0 R /Pg 3 0 R /ID (x) /K [{index}] >>"
        ));
    }
    let mut kids = String::new();
    for index in 0..=count {
        let _ = write!(kids, "{} 0 R ", 9 + index);
    }
    let mcids: Vec<usize> = (0..=count).collect();
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let pdf = one_page_tagged(&kids, "", "", &mcids, &extra, false, true);
    let start = std::time::Instant::now();
    let merged = merged(&Merge::new().add(pdf.clone()).add(pdf).keep_tags(true));
    assert!(start.elapsed() < std::time::Duration::from_secs(60));
    assert!(merged.len() < 8 << 20, "{} bytes", merged.len());
    for id in ["(x)", "(x-2)", &format!("(x-{})", 2 * count)] {
        assert!(contains(&merged, id), "{id}");
    }
    assert!(!contains(&merged, &format!("(x-{})", 2 * count + 1)));
    assert_eq!(
        structure(&merged)
            .iter()
            .filter(|line| line.trim() == "Span")
            .count(),
        2 * count
    );
}

#[test]
fn declares_pdf_ua_only_where_the_tags_are_kept_whole() {
    let error = |merge: Merge| match merge.write() {
        Err(Error::Pdf(error)) => error.to_string(),
        Err(error) => panic!("another error: {error}"),
        Ok(_) => panic!("merged"),
    };
    let ua = |kids: &str, annots: &str, extra: &[&str], tree: bool| {
        Merge::new()
            .add(one_page_tagged(kids, "", annots, &[0, 1], extra, true, tree))
            .keep_links(true)
            .keep_tags(true)
            .title("Sammeldruck")
    };
    let paragraph = "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K [0 1] >>";
    let link = "<< /Type /Annot /Subtype /Link /Rect [20 20 100 40] /Contents (Beispiel) \
                /A << /S /URI /URI (https://example.com/) >> >>";
    // Whole: PDF/UA-1.
    let pdf = merged(&ua("8 0 R", "", &[paragraph], true));
    assert!(declares_pdf_ua(&pdf));
    // Marked content whose element has no type, a link without a tag, no structure tree.
    assert_eq!(
        error(ua(
            "8 0 R",
            "",
            &[
                "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K [0 9 0 R] >>",
                "<< /Type /StructElem /S / /Pg 3 0 R /K [1] >>"
            ],
            true
        )),
        "the document does not meet PDF/UA-1: the tags of page 1 of the merged PDF could not all be kept"
    );
    assert_eq!(
        error(ua("8 0 R", "9 0 R", &[paragraph, link], true)),
        "the document does not meet PDF/UA-1: a link on page 1 of the merged PDF has no tag"
    );
    assert_eq!(
        error(ua("8 0 R", "", &[paragraph], false)),
        "the document does not meet PDF/UA-1: the PDF/UA-1 files have no tags on the pages the merge takes"
    );
    // Without the links, the link without a tag does not matter.
    let pdf = merged(&ua("8 0 R", "9 0 R", &[paragraph, link], true).keep_links(false));
    assert!(declares_pdf_ua(&pdf));
}

#[test]
fn keeps_the_cells_of_a_row_broken_across_pages() {
    // A table whose second row breaks across the pages: its first cell is on both, its second
    // only on the first page. Taking the second page keeps the row with both cells, the second
    // one empty, so that the rows keep their number of columns.
    let content = |mcids: &[usize]| {
        let mut content = String::new();
        for mcid in mcids {
            let _ = write!(
                content,
                "/P <</MCID {mcid}>> BDC BT /F1 12 Tf 20 {} Td (Text) Tj ET EMC ",
                20 + 15 * mcid
            );
        }
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
    };
    let table = handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R /Lang (de) >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] /Resources << /Font << /F1 5 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        "<< /Type /Page /Parent 2 0 R /Contents 8 0 R >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        "<< /Type /StructTreeRoot /K [9 0 R] >>",
        &content(&[0, 1, 2, 3]),
        &content(&[0]),
        "<< /Type /StructElem /S /Table /P 6 0 R /K [10 0 R 11 0 R] >>",
        "<< /Type /StructElem /S /TR /P 9 0 R /K [12 0 R 13 0 R] >>",
        "<< /Type /StructElem /S /TR /P 9 0 R /K [14 0 R 15 0 R] >>",
        "<< /Type /StructElem /S /TD /P 10 0 R /Pg 3 0 R /K [0] >>",
        "<< /Type /StructElem /S /TD /P 10 0 R /Pg 3 0 R /K [1] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /K [2 << /Type /MCR /Pg 4 0 R /MCID 0 >>] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /A << /O /Table /ColSpan 1 >> /K [3] >>",
    ]);
    let pdf = merged(
        &Merge::new()
            .add_pages(table, "2".parse().expect("pages"))
            .keep_tags(true),
    );
    assert_eq!(
        structure(&pdf),
        [
            "Document",
            "  Part (de)",
            "    Table",
            "      TR",
            "        TD",
            "        TD"
        ]
    );
    assert_eq!(kids_of_type(&pdf, "TD"), [vec![0], vec![]]);
    let document = Pdf::new(pdf.clone()).expect("a PDF hayro reads");
    let spans: Vec<i64> = document
        .objects()
        .into_iter()
        .filter_map(Object::into_dict)
        .filter_map(|dict| dict.get::<Dict<'_>>(b"A")?.get::<i64>(b"ColSpan"))
        .collect();
    assert_eq!(spans, [1], "the empty cell keeps its attributes");
}

#[test]
fn shortens_row_spans_past_the_rows_it_keeps() {
    // A cell that spans three rows, the last of which is on the second page: taking the first
    // page keeps two rows, and the cell spans those two.
    let content = |mcids: &[usize]| {
        let mut content = String::new();
        for mcid in mcids {
            let _ = write!(
                content,
                "/P <</MCID {mcid}>> BDC BT /F1 12 Tf 20 {} Td (Text) Tj ET EMC ",
                20 + 15 * mcid
            );
        }
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
    };
    let table = handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R /Lang (de) >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] /Resources << /Font << /F1 5 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        "<< /Type /Page /Parent 2 0 R /Contents 8 0 R >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        "<< /Type /StructTreeRoot /K [9 0 R] >>",
        &content(&[0, 1, 2]),
        &content(&[0]),
        "<< /Type /StructElem /S /Table /P 6 0 R /K [10 0 R] >>",
        "<< /Type /StructElem /S /TBody /P 9 0 R /K [11 0 R 12 0 R 13 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [14 0 R 15 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [16 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [17 0 R] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /A [<< /O /Table /RowSpan 3 /ColSpan 1 >>] /K [0] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /K [1] >>",
        "<< /Type /StructElem /S /TD /P 12 0 R /Pg 3 0 R /K [2] >>",
        "<< /Type /StructElem /S /TD /P 13 0 R /Pg 4 0 R /K [0] >>",
    ]);
    let pdf = merged(
        &Merge::new()
            .add_pages(table.clone(), "1".parse().expect("pages"))
            .keep_tags(true),
    );
    let row_spans = |pdf: &[u8]| -> Vec<i64> {
        let document = Pdf::new(pdf.to_vec()).expect("a PDF hayro reads");
        document
            .objects()
            .into_iter()
            .filter_map(Object::into_dict)
            .filter_map(|dict| {
                dict.get::<Array<'_>>(b"A")?
                    .iter::<Dict<'_>>()
                    .next()?
                    .get::<i64>(b"RowSpan")
            })
            .collect()
    };
    assert_eq!(
        structure(&pdf).iter().filter(|line| line.trim() == "TR").count(),
        2
    );
    assert_eq!(row_spans(&pdf), [2], "the row span is shortened");
    // With every page, it stays.
    let pdf = merged(&Merge::new().add(table).keep_tags(true));
    assert_eq!(row_spans(&pdf), [3]);
}

#[test]
fn keeps_what_tables_and_headings_need_of_pages_it_leaves_out() {
    // A heading and a table on the first page whose first row has a cell that spans into the
    // second row, which is on the second page with the third row. Taking the second page keeps
    // the heading and the first row, empty, so that the levels of the headings go on in order
    // and the rows keep their number of columns; the element without content stays as well.
    let content = |mcids: &[usize]| {
        let mut content = String::new();
        for mcid in mcids {
            let _ = write!(
                content,
                "/P <</MCID {mcid}>> BDC BT /F1 12 Tf 20 {} Td (Text) Tj ET EMC ",
                20 + 15 * mcid
            );
        }
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
    };
    let pdf = handmade(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R /Lang (de) >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] /Resources << /Font << /F1 5 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        "<< /Type /Page /Parent 2 0 R /Contents 8 0 R >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        "<< /Type /StructTreeRoot /K [9 0 R 10 0 R 19 0 R] >>",
        &content(&[0, 1, 2]),
        &content(&[0, 1, 2]),
        "<< /Type /StructElem /S /H1 /P 6 0 R /Pg 3 0 R /K [0] >>",
        "<< /Type /StructElem /S /Table /P 6 0 R /K [11 0 R 12 0 R 13 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [14 0 R 15 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [16 0 R] >>",
        "<< /Type /StructElem /S /TR /P 10 0 R /K [17 0 R 18 0 R] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /A << /O /Table /RowSpan 2 >> /K [1] >>",
        "<< /Type /StructElem /S /TD /P 11 0 R /Pg 3 0 R /K [2] >>",
        "<< /Type /StructElem /S /TD /P 12 0 R /Pg 4 0 R /K [0] >>",
        "<< /Type /StructElem /S /TD /P 13 0 R /Pg 4 0 R /K [1] >>",
        "<< /Type /StructElem /S /TD /P 13 0 R /Pg 4 0 R /K [2] >>",
        "<< /Type /StructElem /S /P /P 6 0 R /K [] >>",
    ]);
    let merged = merged(
        &Merge::new()
            .add_pages(pdf, "2".parse().expect("pages"))
            .keep_tags(true),
    );
    assert_eq!(
        structure(&merged),
        [
            "Document",
            "  Part (de)",
            "    H1",
            "    Table",
            "      TR",
            "        TD",
            "        TD",
            "      TR",
            "        TD",
            "      TR",
            "        TD",
            "        TD",
            "    P",
        ]
    );
    assert_eq!(kids_of_type(&merged, "H1"), [Vec::<i64>::new()]);
    assert_eq!(
        kids_of_type(&merged, "TD"),
        [vec![], vec![], vec![0], vec![1], vec![2]]
    );
}
