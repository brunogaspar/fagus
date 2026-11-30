//! Merging PDF files: the pages of several PDFs, or some of them, one after another in a new PDF.
//!
//! krilla takes each page over as a page of its own (`Document::embed_pdf_pages`, which extracts
//! it with hayro-write): its content stream (decoded and compressed again), its resources (fonts,
//! images, patterns, graphics states, with what they refer to), its transparency group, its media
//! box, crop box and `/Rotate`. A page is therefore as large and turned as it was, and its text
//! stays text. What belongs to the page beyond that is not taken over: its annotations (links,
//! form fields, comments, the appearance of signatures), its trim, bleed and art boxes, its
//! `/UserUnit`, and the entries hayro-write leaves out (`/StructParents`, `/OC` of `XObject`s,
//! `/Metadata`, `/AF`, `/PieceInfo`). Nor is what belongs to the document: its structure tree
//! (tags), outline, named destinations, attachments (the invoice XML of Factur-X), interactive
//! form, signatures, page labels, optional content (layers, which then all show), document
//! metadata and how it opens. The PDF that comes out is an ordinary PDF, neither PDF/A nor PDF/UA.
//!
//! On request ([`MergeOptions`]), the link annotations of the pages and the structure trees of
//! the PDFs are added to the merged PDF afterwards (see `keep`); the merged PDF of PDF/UA-1 files
//! whose tags it keeps is PDF/UA-1 itself.
//!
//! Every page that is to be taken over is checked first as PDF images are: krilla cannot write a
//! page whose objects cannot be read or that refers to objects that do not exist, and decodes its
//! content, which may be no larger than Fagus decodes for an image.

use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::Arc;

use hayro_syntax::{LoadPdfError, Pdf, PdfVersion};

use crate::opening::{self, Unopened};
use crate::pdf_image::{self, Extraction, PdfImageError};
use crate::{Metadata, PdfError, compact};

mod keep;
mod objects;
mod tags;

/// A password no PDF has: a PDF that opens without a password but not with this one is encrypted
/// (with an owner password only).
const PROBE: &str = "\u{1}fagus\u{1}no password\u{1}";

/// Pages of a PDF, as ranges of page numbers from 1, in the order they are to be taken: `1-3,5`
/// for the pages 1, 2, 3 and 5, `2-` for the second page to the last.
///
/// ```
/// use fagus_pdf::PageRanges;
///
/// let pages: PageRanges = "1-3, 5, 8-".parse().unwrap();
/// assert_eq!(pages.to_string(), "1-3,5,8-");
/// assert!("0".parse::<PageRanges>().is_err());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRanges {
    /// The first and last page of each range, from 1; no last page for a range to the end.
    ranges: Vec<(usize, Option<usize>)>,
}

impl PageRanges {
    /// Every page, `1-`.
    pub fn all() -> Self {
        Self {
            ranges: vec![(1, None)],
        }
    }

    /// The pages `first` to `last`, from 1.
    pub fn range(first: usize, last: usize) -> Result<Self, PdfError> {
        Self::parse(&format!("{first}-{last}"))
    }

    /// The pages of a selection such as `1-3,5,8-`: page numbers from 1 and ranges of them,
    /// separated by commas. A range is `first-last` or `first-` to the last page; spaces around
    /// numbers and commas are allowed.
    pub fn parse(text: &str) -> Result<Self, PdfError> {
        let invalid = |reason: &str| PdfError::PageRanges {
            text: text.to_owned(),
            reason: reason.to_owned(),
        };
        let number = |part: &str| -> Result<usize, PdfError> {
            let part = part.trim();
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid("expected page numbers and ranges like `1-3,5,8-`"));
            }
            match part.parse::<usize>() {
                Ok(0) => Err(invalid("pages count from 1")),
                Ok(page) => Ok(page),
                Err(_) => Err(invalid("a page number is too large")),
            }
        };
        let mut ranges = Vec::new();
        for item in text.split(',') {
            let range = match item.split_once('-') {
                None => {
                    let page = number(item)?;
                    (page, Some(page))
                }
                Some((first, last)) if last.trim().is_empty() => (number(first)?, None),
                Some((first, last)) => {
                    let (first, last) = (number(first)?, number(last)?);
                    if last < first {
                        return Err(invalid("a range ends before it begins"));
                    }
                    (first, Some(last))
                }
            };
            ranges.push(range);
        }
        Ok(Self { ranges })
    }

    /// The pages, from 0, of a PDF of `count` pages; the first page number it does not have if
    /// any.
    fn indices(&self, count: usize) -> Result<Vec<usize>, usize> {
        let mut indices = Vec::new();
        for &(first, last) in &self.ranges {
            let last = last.unwrap_or(count);
            for page in [first, last] {
                if page > count {
                    return Err(page);
                }
            }
            indices.extend(first - 1..last);
        }
        Ok(indices)
    }
}

impl FromStr for PageRanges {
    type Err = PdfError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl std::fmt::Display for PageRanges {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut text = String::new();
        for (index, &(first, last)) in self.ranges.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            let _ = match last {
                Some(last) if last == first => write!(text, "{first}"),
                Some(last) => write!(text, "{first}-{last}"),
                None => write!(text, "{first}-"),
            };
        }
        formatter.write_str(&text)
    }
}

/// A PDF to merge: its data and the pages to take of it (all if `None`).
#[derive(Clone, Debug)]
pub struct MergeInput {
    pub data: Arc<Vec<u8>>,
    pub pages: Option<PageRanges>,
}

/// What a merge keeps of the PDFs beyond the content of their pages; nothing by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MergeOptions {
    /// Keeps the link annotations of the pages: links to URIs, and links to pages of the same
    /// PDF that the merge takes (to the first time the merged PDF has the page from the same
    /// input).
    pub keep_links: bool,
    /// Keeps the tags of the PDFs: their structure trees, with what is on the pages the merge
    /// takes, as parts of one structure tree. The merged PDF of PDF/UA-1 files is PDF/UA-1.
    pub keep_tags: bool,
}

impl MergeOptions {
    /// Nothing kept.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps the link annotations of the pages, or not.
    #[must_use]
    pub fn keep_links(mut self, keep: bool) -> Self {
        self.keep_links = keep;
        self
    }

    /// Keeps the tags of the PDFs, or not.
    #[must_use]
    pub fn keep_tags(mut self, keep: bool) -> Self {
        self.keep_tags = keep;
        self
    }
}

/// A page of the merged PDF: which PDF it comes from (by its index among the PDFs opened), the
/// input that takes it, and its index in its PDF.
struct Placed {
    source: usize,
    input: usize,
    page: usize,
}

/// A merged PDF.
#[derive(Debug)]
pub struct Merged {
    pub pdf: Vec<u8>,
    /// How many pages it has.
    pub pages: usize,
}

/// Merges the pages of `inputs` into one PDF with `metadata` (the title, authors, language,
/// creation date and so on of the new document; nothing is taken from the inputs), keeping what
/// `options` asks for. The PDF is PDF 1.7, or PDF 2.0 if an input is.
///
/// With [`MergeOptions::keep_tags`] and only PDF/UA-1 files, the merged PDF is PDF/UA-1 as well,
/// which needs a title, and a language unless the files share one: without them, and where the
/// tags of a page cannot be kept whole, the merge fails with [`PdfError::Conformance`].
pub fn merge(inputs: &[MergeInput], metadata: &Metadata, options: MergeOptions) -> Result<Merged, PdfError> {
    if inputs.is_empty() {
        return Err(PdfError::NothingToMerge);
    }
    // Each PDF once, also where it is added more than once (the same terms after each invoice).
    let mut sources: Vec<Source> = Vec::new();
    let mut taken = Vec::with_capacity(inputs.len());
    let mut version = krilla::configure::PdfVersion::Pdf17;
    for (index, input) in inputs.iter().enumerate() {
        fagus_dom::budget::check_time_now();
        let known = sources
            .iter()
            .position(|source| Arc::ptr_eq(&source.data, &input.data));
        let source = if let Some(source) = known {
            source
        } else {
            fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, input.data.len() as u64);
            let pdf = Arc::new(open(index, &input.data)?);
            if pdf.version() > PdfVersion::Pdf17 {
                version = krilla::configure::PdfVersion::Pdf20;
            }
            sources.push(Source {
                data: Arc::clone(&input.data),
                document: krilla::pdf::PdfDocument::new(Arc::clone(&pdf)),
                pdf,
                checked: rustc_hash::FxHashSet::default(),
            });
            sources.len() - 1
        };
        let pages = sources[source].pages(index, input.pages.as_ref())?;
        taken.push((source, pages));
    }
    // The merged PDF of PDF/UA-1 files whose tags it keeps is PDF/UA-1, which needs a title and
    // a language (the one the files share if the merge gives none).
    let accessible = options.keep_tags && sources.iter().all(|source| declares_pdf_ua(&source.pdf));
    if accessible {
        let missing = |what: &str| PdfError::Conformance {
            standard: "PDF/UA-1".to_owned(),
            problems: format!("the merged PDF of PDF/UA-1 files that keeps their tags needs {what}"),
        };
        if metadata.title.is_none() {
            return Err(missing("a title"));
        }
        let pdfs: Vec<&Pdf> = sources.iter().map(|source| &*source.pdf).collect();
        if metadata.language.is_none() && keep::common_language(&pdfs).is_none() {
            return Err(missing("a language, as the files do not share one"));
        }
    }
    let placed: Vec<Placed> = taken
        .iter()
        .enumerate()
        .flat_map(|(input, (source, pages))| {
            pages.iter().map(move |&page| Placed {
                source: *source,
                input,
                page,
            })
        })
        .collect();
    let configuration = krilla::configure::ConfigurationBuilder::new()
        .with_version(version)
        .finish()
        .map_err(|_| PdfError::Write(format!("PDF {} cannot be written", version.as_str())))?;
    let settings = krilla::SerializeSettings {
        enable_tagging: false,
        configuration,
        ..krilla::SerializeSettings::default()
    };
    let mut document = krilla::Document::new_with(settings);
    let count = placed.len();
    for (source, pages) in taken {
        document.embed_pdf_pages(&sources[source].document, &pages);
    }
    let mut krilla_metadata = krilla::metadata::Metadata::new().producer("Fagus".to_owned());
    if let Some(title) = &metadata.title {
        krilla_metadata = krilla_metadata.title(title.clone());
    }
    if !metadata.authors.is_empty() {
        krilla_metadata = krilla_metadata.authors(metadata.authors.clone());
    }
    if let Some(description) = &metadata.description {
        krilla_metadata = krilla_metadata.description(description.clone());
    }
    if !metadata.keywords.is_empty() {
        krilla_metadata = krilla_metadata.keywords(metadata.keywords.clone());
    }
    if let Some(language) = &metadata.language {
        krilla_metadata = krilla_metadata.language(language.clone());
    }
    if let Some(creator) = &metadata.creator {
        krilla_metadata = krilla_metadata.creator(creator.clone());
    }
    if let Some(created) = metadata.created {
        krilla_metadata = krilla_metadata.creation_date(created.to_krilla());
    }
    document.set_metadata(krilla_metadata);
    fagus_dom::budget::check_time_now();
    let mut pdf = document
        .finish()
        .map_err(|error| PdfError::Write(error.to_string()))?;
    if options.keep_links || options.keep_tags {
        fagus_dom::budget::check_time_now();
        let pdfs: Vec<&Pdf> = sources.iter().map(|source| &*source.pdf).collect();
        pdf = keep::keep(&pdf, &pdfs, &placed, options, metadata, accessible)?;
    }
    // A viewer shows the title in place of the file name, as with the PDFs Fagus renders.
    let catalog: &[(&str, &str)] = if metadata.title.is_some() {
        &[("/ViewerPreferences", "<</DisplayDocTitle true>>")]
    } else {
        &[]
    };
    let pdf = compact::compact(&pdf, catalog, None).unwrap_or(pdf);
    Ok(Merged { pdf, pages: count })
}

/// Whether the XMP metadata of `pdf` declares PDF/UA-1 (`pdfuaid:part` 1).
fn declares_pdf_ua(pdf: &Pdf) -> bool {
    use std::io::Read as _;
    let Some(stream) = pdf
        .xref()
        .get::<hayro_syntax::object::Dict<'_>>(pdf.xref().root_id())
        .and_then(|catalog| catalog.get::<hayro_syntax::object::Stream<'_>>(b"Metadata"))
    else {
        return false;
    };
    // Metadata is usually not compressed (PDF/A forbids it); compressed with Flate, it is read
    // to a limit, so that a small stream cannot fill the memory.
    let raw = stream.raw_data();
    let metadata = match stream.dict().get::<hayro_syntax::object::Name<'_>>(b"Filter") {
        None if !stream.dict().contains_key(b"Filter") => raw.into_owned(),
        Some(filter) if matches!(filter.as_ref(), b"FlateDecode" | b"Fl") => {
            let mut decoded = Vec::new();
            let limit = 16 << 20;
            let mut decoder = flate2::read::ZlibDecoder::new(&raw[..]).take(limit);
            if decoder.read_to_end(&mut decoded).is_err() {
                return false;
            }
            fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, decoded.len() as u64);
            decoded
        }
        _ => return false,
    };
    std::str::from_utf8(&metadata).is_ok_and(xmp_declares_pdf_ua)
}

/// Whether XMP metadata declares PDF/UA-1.
fn xmp_declares_pdf_ua(xmp: &str) -> bool {
    if !xmp.contains("http://www.aiim.org/pdfua/ns/id/") {
        return false;
    }
    // `<pdfuaid:part>1</pdfuaid:part>`, or `pdfuaid:part="1"` as an attribute.
    xmp.match_indices(":part").any(|(at, _)| {
        let rest = xmp[at + 5..].trim_start();
        let rest = rest.strip_prefix('>').or_else(|| {
            rest.strip_prefix('=')
                .map(|rest| rest.trim_start().trim_start_matches(['"', '\'']))
        });
        rest.is_some_and(|rest| {
            let rest = rest.trim_start();
            rest.starts_with('1') && !rest[1..].starts_with(|character: char| character.is_ascii_digit())
        })
    })
}

/// A PDF to merge, opened once however often it is added.
struct Source {
    data: Arc<Vec<u8>>,
    pdf: Arc<Pdf>,
    document: krilla::pdf::PdfDocument,
    /// The pages, from 0, checked so far.
    checked: rustc_hash::FxHashSet<usize>,
}

impl Source {
    /// The pages, from 0, of `pages` (all if `None`) for the `index`th input, each checked as
    /// krilla will extract it.
    fn pages(&mut self, index: usize, pages: Option<&PageRanges>) -> Result<Vec<usize>, PdfError> {
        let count = self.pdf.pages().len();
        let pages = pages
            .map_or_else(|| Ok((0..count).collect()), |pages| pages.indices(count))
            .map_err(|page| PdfError::NoPage {
                input: index,
                page,
                pages: count,
            })?;
        let unreadable = |reason: String| PdfError::Unreadable { input: index, reason };
        for &page in &pages {
            if !self.checked.insert(page) {
                continue;
            }
            fagus_dom::budget::check_time_now();
            let content =
                pdf_image::content_size(self.pdf.pages()[page].raw()).map_err(|error| match error {
                    PdfImageError::TooLarge => unreadable(format!(
                        "page {} holds more content than Fagus decodes (128 MiB)",
                        page + 1
                    )),
                    _ => unreadable(format!("the content of page {} cannot be read", page + 1)),
                })?;
            // krilla decodes the content and compresses it again.
            fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, content);
            if !pdf_image::extractable(&self.pdf, page, Extraction::Page) {
                return Err(unreadable(format!(
                    "page {} refers to objects that cannot be read or do not exist",
                    page + 1
                )));
            }
        }
        Ok(pages)
    }
}

/// The PDF `data` of the `index`th input, opened: one that needs no password and has pages.
fn open(index: usize, data: &Arc<Vec<u8>>) -> Result<Pdf, PdfError> {
    let unreadable = |reason: &str| PdfError::Unreadable {
        input: index,
        reason: reason.to_owned(),
    };
    if !pdf_image::is_pdf(data) {
        return Err(unreadable("it is not a PDF file (it has no `%PDF-` header)"));
    }
    let page_tree = || unreadable("its page tree is nested too deeply or has too many pages");
    let pdf =
        opening::open(data, "", fagus_dom::budget::Kind::Resources, true).map_err(|error| match error {
            Unopened::Load(LoadPdfError::Decryption(_)) => PdfError::Encrypted { input: index },
            // hayro-syntax panics on a few broken encryption dictionaries (a key longer than its
            // revision allows): such a PDF cannot be read.
            Unopened::Load(LoadPdfError::Invalid) | Unopened::Panicked => {
                unreadable("its structure cannot be read")
            }
            Unopened::PageTree => page_tree(),
        })?;
    // One that opens without a password but is encrypted all the same restricts what may be
    // done with it (its owner password lifts the restrictions); a merge would drop them.
    match opening::open(data, PROBE, fagus_dom::budget::Kind::Resources, false) {
        Ok(_) | Err(Unopened::Load(LoadPdfError::Invalid)) => {}
        Err(Unopened::Load(LoadPdfError::Decryption(_)) | Unopened::Panicked) => {
            return Err(PdfError::Encrypted { input: index });
        }
        Err(Unopened::PageTree) => return Err(page_tree()),
    }
    if pdf.pages().is_empty() {
        return Err(unreadable("it has no pages"));
    }
    // hayro-syntax repairs a broken cross-reference table the first time it fails to read an
    // object through it, which changes what later reads find: reading every object once does
    // that now, so that the checks find what krilla finds (see `pdf_image::open`).
    for _ in pdf.objects() {}
    Ok(pdf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_pdf_ua_in_xmp_metadata() {
        let namespace = "xmlns:pdfuaid=\"http://www.aiim.org/pdfua/ns/id/\"";
        for (xmp, declares) in [
            (format!("<x {namespace}><pdfuaid:part>1</pdfuaid:part></x>"), true),
            (format!("<x {namespace} pdfuaid:part=\"1\"/>"), true),
            (format!("<x {namespace} ua:part = '1' />"), true),
            (
                format!("<x {namespace}><pdfuaid:part>2</pdfuaid:part></x>"),
                false,
            ),
            (
                format!("<x {namespace}><pdfuaid:part>12</pdfuaid:part></x>"),
                false,
            ),
            ("<pdfuaid:part>1</pdfuaid:part>".to_owned(), false),
            (format!("<x {namespace}/>"), false),
        ] {
            assert_eq!(xmp_declares_pdf_ua(&xmp), declares, "{xmp}");
        }
    }

    #[test]
    fn reads_page_ranges() {
        let pages = |text: &str| PageRanges::parse(text).map(|pages| pages.indices(10));
        assert_eq!(pages("1").unwrap(), Ok(vec![0]));
        assert_eq!(pages(" 2 - 4 , 1 ").unwrap(), Ok(vec![1, 2, 3, 0]));
        assert_eq!(pages("9-").unwrap(), Ok(vec![8, 9]));
        assert_eq!(pages("3,3").unwrap(), Ok(vec![2, 2]));
        assert_eq!(pages("4-11").unwrap(), Err(11));
        assert_eq!(pages("12-").unwrap(), Err(12));
        assert_eq!(PageRanges::all().indices(3), Ok(vec![0, 1, 2]));
        assert_eq!(PageRanges::range(2, 3).unwrap().indices(3), Ok(vec![1, 2]));
        for (text, reason) in [
            ("", "expected page numbers and ranges like `1-3,5,8-`"),
            ("1,,2", "expected page numbers and ranges like `1-3,5,8-`"),
            ("-3", "expected page numbers and ranges like `1-3,5,8-`"),
            ("1-2-3", "expected page numbers and ranges like `1-3,5,8-`"),
            ("+1", "expected page numbers and ranges like `1-3,5,8-`"),
            ("a", "expected page numbers and ranges like `1-3,5,8-`"),
            ("0", "pages count from 1"),
            ("0-2", "pages count from 1"),
            ("3-2", "a range ends before it begins"),
            ("99999999999999999999999", "a page number is too large"),
        ] {
            let Err(PdfError::PageRanges {
                text: given,
                reason: found,
            }) = PageRanges::parse(text)
            else {
                panic!("`{text}` was read");
            };
            assert_eq!((given.as_str(), found.as_str()), (text, reason), "{text}");
        }
        assert_eq!(
            PageRanges::parse("1-3, 5,5-5, 8-").unwrap().to_string(),
            "1-3,5,5,8-"
        );
    }
}
