//! Keeping the links and the tags of the merged pages ([`super::MergeOptions`]).
//!
//! krilla takes each page over as a page: hayro-write writes its content stream as it is, with
//! its media box, crop box and rotation. The user space of a page therefore stays what it was,
//! so a link keeps its rectangle as it is, and the marked content of the page (`BDC` with an
//! `MCID`) stays where the structure tree of its PDF points to. After krilla has written the
//! merged PDF, an update adds what krilla leaves out: the link annotations of the pages, and a
//! structure tree made of those of the PDFs, with the parent tree that leads from the marked
//! content and the links back to their structure elements.

use std::collections::HashMap;
use std::fmt::Write as _;

use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, ObjRef, Object};

use super::objects::{self, resolve};
use super::tags;
use super::{MergeOptions, Placed};
use crate::update::{self, Update};
use crate::{Metadata, PdfError, parse, xmp};

/// How deep named destinations and the trees they are in are followed.
const DEPTH: u8 = 32;
/// The longest URI of a link kept, in bytes.
const MAX_URI: usize = 1 << 20;

/// Adds the links and the tags of the pages `placed` (one for each page of `pdf`, in order) of
/// the PDFs `sources` to the merged PDF `pdf`, as `options` asks. With `accessible`, the merged
/// PDF declares PDF/UA-1 if it gets a structure tree.
pub(super) fn keep(
    pdf: &[u8],
    sources: &[&Pdf],
    placed: &[Placed],
    options: MergeOptions,
    metadata: &Metadata,
    accessible: bool,
) -> Result<Vec<u8>, PdfError> {
    let failed = || PdfError::Write("the links and tags of the merged pages could not be written".to_owned());
    let mut update = Update::new(pdf).ok_or_else(failed)?;
    let root = update.root().ok_or_else(failed)?;
    let pages = page_numbers(&update, root).ok_or_else(failed)?;
    if pages.len() != placed.len() {
        return Err(failed());
    }
    // The pages of each PDF by their objects, and where each page of an input comes first.
    let by_object: Vec<HashMap<ObjRef, usize>> = sources
        .iter()
        .map(|pdf| {
            pdf.pages()
                .iter()
                .enumerate()
                .filter_map(|(index, page)| Some((page.raw().obj_id()?.into(), index)))
                .collect()
        })
        .collect();
    let mut first: HashMap<(usize, usize), usize> = HashMap::new();
    for (index, place) in placed.iter().enumerate() {
        first.entry((place.input, place.page)).or_insert(index);
    }

    // The links of each page, numbered now, written once the tags give them their keys.
    let mut named: Vec<Option<Destinations<'_>>> = sources.iter().map(|_| None).collect();
    let mut links: Vec<Vec<Link>> = Vec::with_capacity(placed.len());
    for (index, place) in placed.iter().enumerate() {
        fagus_dom::budget::check_time_now();
        let mut kept = Vec::new();
        if options.keep_links {
            let pdf = sources[place.source];
            let target = |page: usize| first.get(&(place.input, page)).map(|&index| pages[index]);
            let destinations = named[place.source].get_or_insert_with(|| Destinations::new(pdf));
            for (source, dictionary) in page_links(
                pdf,
                destinations,
                place.page,
                &by_object[place.source],
                &target,
                pages[index],
            ) {
                fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, dictionary.len() as u64);
                kept.push(Link {
                    number: update.reserve(),
                    source,
                    dictionary,
                });
            }
        }
        links.push(kept);
    }

    let tree = if options.keep_tags {
        let annotations: HashMap<(usize, ObjRef), u32> = links
            .iter()
            .enumerate()
            .flat_map(|(page, links)| {
                links
                    .iter()
                    .filter_map(move |link| Some(((page, link.source?), link.number)))
            })
            .collect();
        tags::copy(&mut update, sources, placed, &by_object, &pages, &annotations)
    } else {
        None
    };
    if accessible {
        check_accessible(tree.as_ref(), sources, placed, &links)?;
    }

    for (index, (place, links)) in placed.iter().zip(&links).enumerate() {
        let key = tree.as_ref().and_then(|tree| tree.pages[index]);
        if links.is_empty() && key.is_none() {
            continue;
        }
        let mut dictionary = update.dictionary(pages[index]).ok_or_else(failed)?;
        if !links.is_empty() {
            let mut annots = String::from("[");
            for link in links {
                let mut body = link.dictionary.clone();
                if let Some(key) = tree.as_ref().and_then(|tree| tree.annotations.get(&link.number)) {
                    body = update::with_entry(&body, "/StructParent", &key.to_string());
                }
                update.set(link.number, body.into_bytes());
                let _ = write!(annots, "{} 0 R ", link.number);
            }
            annots.push(']');
            dictionary = update::with_entry(&dictionary, "/Annots", &annots);
            // PDF/UA asks for the order of the structure where a page has annotations.
            if let Some(tabs) = sources[place.source].pages()[place.page]
                .raw()
                .get::<Name<'_>>(b"Tabs")
            {
                let mut value = String::new();
                objects::name(&mut value, tabs.as_ref());
                dictionary = update::with_entry(&dictionary, "/Tabs", &value);
            }
        }
        if let Some(key) = key {
            dictionary = update::with_entry(&dictionary, "/StructParents", &key.to_string());
        }
        update.set(pages[index], dictionary.into_bytes());
    }

    let tagged = tree.is_some();
    if let Some(tree) = &tree {
        let mut catalog = update.dictionary(root).ok_or_else(failed)?;
        catalog = update::with_entry(&catalog, "/StructTreeRoot", &format!("{} 0 R", tree.root));
        catalog = update::with_entry(&catalog, "/MarkInfo", "<</Marked true>>");
        // The language the PDFs share, unless the merge gives one.
        if metadata.language.is_none()
            && let Some(language) = common_language(sources)
        {
            let mut value = String::new();
            objects::string(&mut value, &language);
            catalog = update::with_entry(&catalog, "/Lang", &value);
        }
        update.set(root, catalog.into_bytes());
    }
    let pdf = update.finish().ok_or_else(failed)?;
    if accessible && tagged {
        let extension = xmp::Extension {
            descriptions:
                "<rdf:Description rdf:about=\"\" xmlns:pdfuaid=\"http://www.aiim.org/pdfua/ns/id/\">\
                           <pdfuaid:part>1</pdfuaid:part></rdf:Description>"
                    .to_owned(),
            schemas: String::new(),
        };
        return xmp::extend(pdf, &extension).ok_or_else(failed);
    }
    Ok(pdf)
}

/// Checks that the merged PDF of PDF/UA-1 files with the structure tree `tree` is PDF/UA-1
/// itself: that it has a structure tree, that an element has each marked content of its pages,
/// and that one has each link it keeps. Where a structure tree could not be kept whole (marked
/// content in form `XObject`s, elements too deep, without a type or that refer to themselves),
/// the merge fails rather than declare PDF/UA-1 for a PDF that is not.
fn check_accessible(
    tree: Option<&tags::Tree>,
    sources: &[&Pdf],
    placed: &[Placed],
    links: &[Vec<Link>],
) -> Result<(), PdfError> {
    let fail = |problem: String| PdfError::Conformance {
        standard: "PDF/UA-1".to_owned(),
        problems: problem,
    };
    let Some(tree) = tree else {
        return Err(fail(
            "the PDF/UA-1 files have no tags on the pages the merge takes".to_owned(),
        ));
    };
    let mut mcids: HashMap<(usize, usize), Vec<i64>> = HashMap::new();
    for (index, place) in placed.iter().enumerate() {
        fagus_dom::budget::check_time_now();
        let page_mcids = mcids
            .entry((place.source, place.page))
            .or_insert_with(|| tags::page_mcids(sources[place.source], place.page));
        if page_mcids
            .iter()
            .any(|mcid| !tree.marked[index].contains_key(mcid))
        {
            return Err(fail(format!(
                "the tags of page {} of the merged PDF could not all be kept",
                index + 1
            )));
        }
        if links[index]
            .iter()
            .any(|link| !tree.annotations.contains_key(&link.number))
        {
            return Err(fail(format!(
                "a link on page {} of the merged PDF has no tag",
                index + 1
            )));
        }
    }
    Ok(())
}

/// A link annotation to add: its number in the merged PDF, its object in its PDF, and its
/// dictionary, but for `/StructParent`.
struct Link {
    number: u32,
    source: Option<ObjRef>,
    dictionary: String,
}

/// The numbers of the pages of the PDF krilla has written, in order.
fn page_numbers(update: &Update<'_>, root: u32) -> Option<Vec<u32>> {
    fn collect(update: &Update<'_>, number: u32, depth: u8, out: &mut Vec<u32>) -> Option<()> {
        let dictionary = update.dictionary(number)?;
        match parse::entry(&dictionary, "/Kids") {
            Some(kids) if depth > 0 => {
                for kid in update::references(kids) {
                    collect(update, kid, depth - 1, out)?;
                }
            }
            Some(_) => return None,
            None => out.push(number),
        }
        Some(())
    }
    let catalog = update.dictionary(root)?;
    let tree = update::reference(parse::entry(&catalog, "/Pages")?)?;
    let mut pages = Vec::new();
    collect(update, tree, 16, &mut pages)?;
    Some(pages)
}

/// The language of the document catalog of every PDF, if they share one.
pub(super) fn common_language(sources: &[&Pdf]) -> Option<Vec<u8>> {
    let mut common: Option<Vec<u8>> = None;
    for pdf in sources {
        let catalog = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id())?;
        let language = catalog
            .get::<hayro_syntax::object::String<'_>>(b"Lang")?
            .as_bytes()
            .to_vec();
        if language.is_empty() || common.as_ref().is_some_and(|common| *common != language) {
            return None;
        }
        common = Some(language);
    }
    common
}

/// The link annotations of the page `page` of `pdf`, each with its object and its dictionary for
/// the page `number` of the merged PDF: links to URIs, and links to pages of the same PDF that
/// `target` finds in the merged PDF. Other links (to other files, scripts, named actions) are left
/// out.
fn page_links<'a>(
    pdf: &'a Pdf,
    destinations: &Destinations<'a>,
    page: usize,
    by_object: &HashMap<ObjRef, usize>,
    target: &dyn Fn(usize) -> Option<u32>,
    number: u32,
) -> Vec<(Option<ObjRef>, String)> {
    let mut links = Vec::new();
    let Some(annots) = pdf.pages()[page].raw().get::<Array<'_>>(b"Annots") else {
        return links;
    };
    for item in annots.raw_iter() {
        let source = item.as_obj_ref();
        let Some(Object::Dict(annot)) = resolve(pdf, item) else {
            continue;
        };
        if annot.get::<Name<'_>>(b"Subtype").as_deref() != Some(&b"Link"[..]) {
            continue;
        }
        // Four numbers, also where they are indirect objects; a link without them is left out.
        let Some(rect) = annot.get::<Array<'_>>(b"Rect").and_then(|rect| {
            let numbers: Vec<f64> = rect
                .raw_iter()
                .map(|item| match resolve(pdf, item) {
                    Some(Object::Number(number)) if number.as_f64().is_finite() => Some(number.as_f64()),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            (numbers.len() == 4).then_some(numbers)
        }) else {
            continue;
        };
        let action = match annot.get::<Dict<'_>>(b"A") {
            Some(action) => match action.get::<Name<'_>>(b"S").as_deref() {
                // A URI longer than any browser takes is no link.
                Some(b"URI") => action
                    .get::<hayro_syntax::object::String<'_>>(b"URI")
                    .filter(|uri| uri.as_bytes().len() <= MAX_URI)
                    .map(|uri| {
                        let mut value = String::from("/A<</S/URI/URI");
                        objects::string(&mut value, uri.as_bytes());
                        value.push_str(">>");
                        value
                    }),
                Some(b"GoTo") => action
                    .get::<Object<'_>>(b"D")
                    .and_then(|destination| goto(pdf, destination, destinations, by_object, target, DEPTH)),
                _ => None,
            },
            None => annot
                .get::<Object<'_>>(b"Dest")
                .and_then(|destination| goto(pdf, destination, destinations, by_object, target, DEPTH)),
        };
        let Some(action) = action else {
            continue;
        };
        let mut dictionary = format!("<</Type/Annot/Subtype/Link/P {number} 0 R/Rect[");
        for (index, value) in rect.into_iter().enumerate() {
            if index > 0 {
                dictionary.push(' ');
            }
            objects::number(&mut dictionary, value);
        }
        dictionary.push(']');
        for key in ["Border", "BS", "C", "H", "F", "Contents", "QuadPoints", "M"] {
            if let Some(value) = annot.get::<Object<'_>>(key.as_bytes()) {
                let _ = write!(dictionary, "/{key} ");
                objects::direct(&mut dictionary, pdf, &value, 2);
            }
        }
        dictionary.push_str(&action);
        dictionary.push_str(">>");
        links.push((source, dictionary));
    }
    links
}

/// The `/Dest` of a link to the destination `destination` of `pdf` (an explicit destination, a
/// named one, or a dictionary with `/D`), on the page of the merged PDF that `target` finds.
fn goto<'a>(
    pdf: &'a Pdf,
    destination: Object<'a>,
    destinations: &Destinations<'a>,
    by_object: &HashMap<ObjRef, usize>,
    target: &dyn Fn(usize) -> Option<u32>,
    depth: u8,
) -> Option<String> {
    let depth = depth.checked_sub(1)?;
    match destination {
        Object::Array(items) => {
            let mut items = items.raw_iter();
            let page = match items.next()? {
                MaybeRef::Ref(reference) => *by_object.get(&reference)?,
                MaybeRef::NotRef(Object::Number(index)) => {
                    let index = index.as_f64();
                    (index >= 0.0 && index.fract() == 0.0 && index < pdf.pages().len() as f64)
                        .then_some(index as usize)?
                }
                MaybeRef::NotRef(_) => return None,
            };
            let mut value = format!("/Dest[{} 0 R", target(page)?);
            for item in items {
                value.push(' ');
                match resolve(pdf, item) {
                    Some(item @ (Object::Name(_) | Object::Number(_) | Object::Null(_))) => {
                        objects::direct(&mut value, pdf, &item, 0);
                    }
                    _ => value.push_str("null"),
                }
            }
            value.push(']');
            Some(value)
        }
        Object::Dict(dict) => goto(
            pdf,
            dict.get::<Object<'_>>(b"D")?,
            destinations,
            by_object,
            target,
            depth,
        ),
        Object::Name(name) => {
            let found = destinations
                .dictionary
                .as_ref()?
                .get::<Object<'_>>(name.as_ref())?;
            goto(pdf, found, destinations, by_object, target, depth)
        }
        Object::String(name) => {
            let found = destinations.tree.get(name.as_bytes())?.clone();
            goto(pdf, found, destinations, by_object, target, depth)
        }
        _ => None,
    }
}

/// The named destinations of a PDF: those of the name tree `/Names /Dests` and of the
/// dictionary `/Dests`, read once for all its links.
struct Destinations<'a> {
    tree: HashMap<Vec<u8>, Object<'a>>,
    dictionary: Option<Dict<'a>>,
}

impl<'a> Destinations<'a> {
    fn new(pdf: &'a Pdf) -> Self {
        let catalog = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id());
        let mut tree = HashMap::new();
        if let Some(root) = catalog
            .as_ref()
            .and_then(|catalog| catalog.get::<Dict<'_>>(b"Names"))
            .and_then(|names| names.get::<Dict<'_>>(b"Dests"))
        {
            let mut visited = std::collections::HashSet::new();
            collect(pdf, &root, DEPTH, &mut visited, &mut tree);
        }
        Self {
            tree,
            dictionary: catalog.and_then(|catalog| catalog.get::<Dict<'_>>(b"Dests")),
        }
    }
}

/// Collects the names and values of the name tree `node` into `out`, each node once.
fn collect<'a>(
    pdf: &'a Pdf,
    node: &Dict<'a>,
    depth: u8,
    visited: &mut std::collections::HashSet<ObjRef>,
    out: &mut HashMap<Vec<u8>, Object<'a>>,
) {
    fagus_dom::budget::check_time_now();
    if let Some(names) = node.get::<Array<'_>>(b"Names") {
        let mut items = names.raw_iter();
        while let (Some(name), Some(value)) = (items.next(), items.next()) {
            if let (Some(Object::String(name)), Some(value)) = (resolve(pdf, name), resolve(pdf, value)) {
                fagus_dom::budget::charge(
                    fagus_dom::budget::Kind::Resources,
                    64 + name.as_bytes().len() as u64,
                );
                out.entry(name.as_bytes().to_vec()).or_insert(value);
            }
        }
    }
    let (Some(depth), Some(kids)) = (depth.checked_sub(1), node.get::<Array<'_>>(b"Kids")) else {
        return;
    };
    for kid in kids.raw_iter() {
        if kid
            .as_obj_ref()
            .is_some_and(|reference| !visited.insert(reference))
        {
            continue;
        }
        if let Some(Object::Dict(kid)) = resolve(pdf, kid) {
            collect(pdf, &kid, depth, visited, out);
        }
    }
}
