//! The structure tree of a merged PDF, made of those of the PDFs it takes pages of.
//!
//! Each run of pages an input takes, up to a page it takes again, gets a copy of the structure
//! tree of its PDF with only what is on those pages: an element whose content is all on other
//! pages is left out, an element without content stays. The copy is a `Part` of the merged
//! PDF's `Document` (the `Document` of a PDF becomes the `Part`), with the language of the PDF.
//! The marked content stays in the content streams as it is, so an element refers to it with
//! the same `MCID`s on the page it is on now; a link refers to the link annotation that the merge
//! keeps of it, or to nothing if the links are not kept. Marked content in form `XObject`s
//! (`/Stm`) is not kept: hayro-write leaves out the `/StructParents` of `XObject`s, and krilla
//! puts no marked content in them. Role maps and class maps are merged; a name two PDFs map
//! differently becomes what it stands for in the PDF that maps it differently. IDs stay, made
//! unique where an element is copied more than once.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, MaybeRef, Name, ObjRef, Object};

use super::Placed;
use super::objects::{self, resolve};
use crate::update::Update;

/// How deep a structure tree is copied; deeper elements are left out.
const DEPTH: usize = 256;
/// The largest marked-content identifier kept: a page's array in the parent tree has an entry
/// for each one up to the largest.
const MCID: i64 = 100_000;
/// How often a name is looked up in a role map, to the name it stands for.
const ROLES: usize = 16;

/// The structure tree of the merged PDF.
pub(super) struct Tree {
    /// The structure tree root.
    pub(super) root: u32,
    /// The key in the parent tree of each page of the merged PDF that has marked content.
    pub(super) pages: Vec<Option<usize>>,
    /// The key in the parent tree of each link annotation that an element refers to, by its
    /// number.
    pub(super) annotations: HashMap<u32, usize>,
    /// The MCIDs of each page of the merged PDF that an element has.
    pub(super) marked: Vec<BTreeMap<i64, u32>>,
}

/// Copies the structure trees of `sources` for the pages `placed` (whose numbers in the merged
/// PDF are `pages`), with the link annotations `annotations` (by page of the merged PDF and
/// object in its PDF): `None` if none of them has tags on these pages.
pub(super) fn copy(
    update: &mut Update<'_>,
    sources: &[&Pdf],
    placed: &[Placed],
    by_object: &[HashMap<ObjRef, usize>],
    pages: &[u32],
    annotations: &HashMap<(usize, ObjRef), u32>,
) -> Option<Tree> {
    let roots: Vec<Option<Dict<'_>>> = sources.iter().map(|pdf| structure_root(pdf)).collect();
    let maps = Maps::new(sources, &roots);
    let mut parts = Vec::new();
    let mut start = 0;
    while start < placed.len() {
        // A run of pages of one input, up to a page it takes again.
        let input = placed[start].input;
        let mut run: HashMap<usize, usize> = HashMap::new();
        let mut end = start;
        while end < placed.len() && placed[end].input == input && !run.contains_key(&placed[end].page) {
            run.insert(placed[end].page, end);
            end += 1;
        }
        let source = placed[start].source;
        if let Some(root) = &roots[source] {
            let copier = Copier {
                pdf: sources[source],
                pages: &run,
                by_object: &by_object[source],
                annotations,
                roles: &maps.renamed[source],
                role_map: &maps.roles,
                classes: &maps.dropped_classes[source],
            };
            if let Some(part) = copier.part(root) {
                parts.push(part);
            }
        }
        start = end;
    }
    if parts.is_empty() {
        return None;
    }

    let root = update.reserve();
    let mut writer = Writer {
        update,
        pages,
        marked: vec![BTreeMap::new(); pages.len()],
        annotations: Vec::new(),
        claimed: HashSet::new(),
        ids: BTreeMap::new(),
        suffixes: HashMap::new(),
    };
    let document = Node {
        role: b"Document".to_vec(),
        entries: Vec::new(),
        id: None,
        kids: parts.into_iter().map(Kid::Node).collect(),
        kept: true,
    };
    let document = writer.write(document, root);

    // The parent tree: for each page with marked content the elements of its MCIDs, then the
    // element of each link annotation.
    let mut nums = String::new();
    let mut keys = vec![None; pages.len()];
    let mut key = 0;
    for (page, marked) in writer.marked.iter().enumerate() {
        let Some((&last, _)) = marked.last_key_value() else {
            continue;
        };
        let mut array = String::from("[");
        for mcid in 0..=last {
            match marked.get(&mcid) {
                Some(element) => {
                    let _ = write!(array, "{element} 0 R ");
                }
                None => array.push_str("null "),
            }
        }
        array.push(']');
        fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, array.len() as u64);
        let number = writer.update.add(array.into_bytes());
        let _ = write!(nums, "{key} {number} 0 R ");
        keys[page] = Some(key);
        key += 1;
    }
    let mut annotation_keys = HashMap::new();
    for &(annotation, element) in &writer.annotations {
        let _ = write!(nums, "{key} {element} 0 R ");
        annotation_keys.insert(annotation, key);
        key += 1;
    }
    let mut body = format!(
        "<</Type/StructTreeRoot/K {document} 0 R/ParentTree<</Nums[{}]>>/ParentTreeNextKey {key}",
        nums.trim_end()
    );
    if !maps.roles.is_empty() {
        body.push_str("/RoleMap<<");
        for (from, to) in &maps.roles {
            objects::name(&mut body, from);
            objects::name(&mut body, to);
        }
        body.push_str(">>");
    }
    if !maps.classes.is_empty() {
        body.push_str("/ClassMap<<");
        for (class, attributes) in &maps.classes {
            objects::name(&mut body, class);
            body.push(' ');
            body.push_str(attributes);
        }
        body.push_str(">>");
    }
    if !writer.ids.is_empty() {
        body.push_str("/IDTree<</Names[");
        for (id, element) in &writer.ids {
            objects::string(&mut body, id);
            let _ = write!(body, " {element} 0 R ");
        }
        body.push_str("]>>");
    }
    body.push_str(">>");
    writer.update.set(root, body.into_bytes());
    Some(Tree {
        root,
        pages: keys,
        annotations: annotation_keys,
        marked: writer.marked,
    })
}

/// The MCIDs of the marked content of the page `page` of `pdf`, in its content stream (inline
/// or as a property list of its resources).
pub(super) fn page_mcids(pdf: &Pdf, page: usize) -> Vec<i64> {
    use hayro_syntax::content::ops::TypedInstruction;
    let page = &pdf.pages()[page];
    let mut mcids = Vec::new();
    let mut operations = page.typed_operations();
    while let Some(operation) = operations.next() {
        let TypedInstruction::BeginMarkedContentWithProperties(operation) = operation else {
            continue;
        };
        let properties = match operation.1 {
            Object::Dict(dict) => Some(dict.clone()),
            Object::Name(name) => page.resources().properties.get::<Dict<'_>>(name.as_ref()),
            _ => None,
        };
        if let Some(mcid) =
            properties.and_then(|properties| properties.get::<hayro_syntax::object::Number>(b"MCID"))
        {
            mcids.push(mcid.as_i64());
        }
    }
    mcids
}

/// The structure tree root of a PDF, if it has one.
fn structure_root(pdf: &Pdf) -> Option<Dict<'_>> {
    pdf.xref()
        .get::<Dict<'_>>(pdf.xref().root_id())?
        .get::<Dict<'_>>(b"StructTreeRoot")
}

/// The role maps and class maps of the PDFs, merged.
struct Maps {
    roles: BTreeMap<Vec<u8>, Vec<u8>>,
    classes: BTreeMap<Vec<u8>, String>,
    /// For each PDF, the names it maps differently from a PDF before it, and what they stand
    /// for in it.
    renamed: Vec<HashMap<Vec<u8>, Vec<u8>>>,
    /// For each PDF, the classes it defines differently from a PDF before it.
    dropped_classes: Vec<HashSet<Vec<u8>>>,
}

impl Maps {
    fn new(sources: &[&Pdf], roots: &[Option<Dict<'_>>]) -> Self {
        let mut maps = Self {
            roles: BTreeMap::new(),
            classes: BTreeMap::new(),
            renamed: Vec::with_capacity(sources.len()),
            dropped_classes: Vec::with_capacity(sources.len()),
        };
        for (pdf, root) in sources.iter().zip(roots) {
            let mut renamed = HashMap::new();
            let mut dropped = HashSet::new();
            if let Some(root) = root {
                let own: HashMap<Vec<u8>, Vec<u8>> = root
                    .get::<Dict<'_>>(b"RoleMap")
                    .map(|map| {
                        map.keys()
                            .filter_map(|key| {
                                let to = map.get::<Name<'_>>(key.as_ref())?;
                                // A mapping from or to the empty name maps nothing.
                                (!key.as_ref().is_empty() && !to.as_ref().is_empty())
                                    .then(|| (key.as_ref().to_vec(), to.as_ref().to_vec()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for (from, to) in &own {
                    match maps.roles.get(from) {
                        Some(known) if known != to => {
                            // What the name stands for in this PDF, in the end.
                            let mut name = to.clone();
                            for _ in 0..ROLES {
                                match own.get(&name) {
                                    Some(next) if *next != name => name.clone_from(next),
                                    _ => break,
                                }
                            }
                            renamed.insert(from.clone(), name);
                        }
                        Some(_) => {}
                        None => {
                            maps.roles.insert(from.clone(), to.clone());
                        }
                    }
                }
                if let Some(map) = root.get::<Dict<'_>>(b"ClassMap") {
                    for key in map.keys() {
                        let Some(value) = map.get::<Object<'_>>(key.as_ref()) else {
                            continue;
                        };
                        let mut attributes = String::new();
                        objects::direct(&mut attributes, pdf, &value, objects::DEPTH);
                        match maps.classes.get(key.as_ref()) {
                            Some(known) if *known != attributes => {
                                dropped.insert(key.as_ref().to_vec());
                            }
                            Some(_) => {}
                            None => {
                                maps.classes.insert(key.as_ref().to_vec(), attributes);
                            }
                        }
                    }
                }
            }
            maps.renamed.push(renamed);
            maps.dropped_classes.push(dropped);
        }
        maps
    }
}

/// A structure element to write: its type, its other entries (written), its ID, its kids, and
/// whether some of its content in its PDF is kept.
struct Node {
    role: Vec<u8>,
    entries: Vec<(Vec<u8>, String)>,
    id: Option<Vec<u8>>,
    kids: Vec<Kid>,
    kept: bool,
}

/// A kid of a structure element: marked content on a page of the merged PDF (by its index), a
/// link annotation (by its number), or an element.
enum Kid {
    Marked { page: usize, mcid: i64 },
    Annotation { page: usize, number: u32 },
    Node(Node),
}

/// A kid as copied: the kid if it stays, whether it had content in its PDF, whether some of
/// that content is kept, and whether it is needed all the same (a heading, which stays empty, so
/// that the headings keep their order of levels).
struct Copied {
    kid: Option<Kid>,
    content: bool,
    kept: bool,
    needed: bool,
}

/// Copies the structure tree of a PDF for a run of its pages.
struct Copier<'a, 'b> {
    pdf: &'a Pdf,
    /// The pages of the run: the page of the PDF, from 0, to the page of the merged PDF.
    pages: &'b HashMap<usize, usize>,
    /// The pages of the PDF by their objects.
    by_object: &'b HashMap<ObjRef, usize>,
    /// The link annotations kept, by page of the merged PDF and object in its PDF.
    annotations: &'b HashMap<(usize, ObjRef), u32>,
    /// The names this PDF maps differently from one before it, and what they stand for.
    roles: &'b HashMap<Vec<u8>, Vec<u8>>,
    /// The merged role map.
    role_map: &'b BTreeMap<Vec<u8>, Vec<u8>>,
    /// The classes this PDF defines differently from one before it.
    classes: &'b HashSet<Vec<u8>>,
}

impl<'a> Copier<'a, '_> {
    /// The `Part` of the merged PDF's `Document` with the tree of `root`, if any of its content
    /// is on the pages of the run.
    fn part(&self, root: &Dict<'a>) -> Option<Node> {
        let mut visited = HashSet::new();
        let mut kids = Vec::new();
        let mut kept = false;
        if let Some(item) = root.get_raw::<Object<'_>>(b"K") {
            for item in items(self.pdf, item) {
                let copied = self.kid(item, None, 1, &mut visited);
                kept |= copied.kept;
                kids.extend(copied.kid);
            }
        }
        if !kept {
            return None;
        }
        let language = self
            .pdf
            .xref()
            .get::<Dict<'_>>(self.pdf.xref().root_id())
            .and_then(|catalog| catalog.get::<hayro_syntax::object::String<'_>>(b"Lang"))
            .map(|language| {
                let mut value = String::new();
                objects::string(&mut value, language.as_bytes());
                value
            });
        // The `Document` of the PDF becomes the `Part`; other elements at the top go into one.
        let mut part = match kids.as_mut_slice() {
            [Kid::Node(node)] if self.stands_for(&node.role) == b"Document" => match kids.pop() {
                Some(Kid::Node(node)) => node,
                _ => return None,
            },
            _ => Node {
                role: Vec::new(),
                entries: Vec::new(),
                id: None,
                kids,
                kept: true,
            },
        };
        part.role = b"Part".to_vec();
        if let Some(language) = language
            && !part.entries.iter().any(|(key, _)| key == b"Lang")
        {
            part.entries.push((b"Lang".to_vec(), language));
        }
        Some(part)
    }

    /// What a type stands for in the merged role map.
    fn stands_for<'n>(&'n self, role: &'n [u8]) -> &'n [u8] {
        let mut name = role;
        for _ in 0..ROLES {
            match self.role_map.get(name) {
                Some(next) if next.as_slice() != name => name = next,
                _ => break,
            }
        }
        name
    }

    /// Copies a kid of an element whose content is on the page `page` of the PDF (unless it
    /// says otherwise), `depth` levels below the root.
    fn kid(
        &self,
        item: MaybeRef<Object<'a>>,
        page: Option<usize>,
        depth: usize,
        visited: &mut HashSet<ObjRef>,
    ) -> Copied {
        let gone = Copied {
            kid: None,
            content: false,
            kept: false,
            needed: false,
        };
        let reference = item.as_obj_ref();
        let Some(object) = resolve(self.pdf, item) else {
            return gone;
        };
        let marked = |page: Option<usize>, mcid: f64| {
            let kept = page
                .and_then(|page| self.pages.get(&page))
                .filter(|_| mcid >= 0.0 && mcid.fract() == 0.0 && mcid <= MCID as f64)
                .map(|&page| Kid::Marked {
                    page,
                    mcid: mcid as i64,
                });
            Copied {
                kept: kept.is_some(),
                kid: kept,
                content: true,
                needed: false,
            }
        };
        let dict = match object {
            Object::Number(mcid) if reference.is_none() => return marked(page, mcid.as_f64()),
            Object::Dict(dict) => dict,
            _ => return gone,
        };
        let own_page = dict
            .get_ref(b"Pg")
            .and_then(|reference| self.by_object.get(&reference).copied());
        match dict.get::<Name<'_>>(b"Type").as_deref() {
            Some(b"MCR") => {
                if dict.contains_key(b"Stm") {
                    return Copied {
                        content: true,
                        ..gone
                    };
                }
                let Some(mcid) = dict.get::<hayro_syntax::object::Number>(b"MCID") else {
                    return gone;
                };
                return marked(own_page.or(page), mcid.as_f64());
            }
            Some(b"OBJR") => {
                let kept = own_page
                    .or(page)
                    .and_then(|page| self.pages.get(&page))
                    .and_then(|&page| {
                        let number = *self.annotations.get(&(page, dict.get_ref(b"Obj")?))?;
                        Some(Kid::Annotation { page, number })
                    });
                return Copied {
                    kept: kept.is_some(),
                    kid: kept,
                    content: true,
                    needed: false,
                };
            }
            _ => {}
        }
        if depth > DEPTH || reference.is_some_and(|reference| !visited.insert(reference)) {
            return gone;
        }
        let Some(role) = dict.get::<Name<'_>>(b"S") else {
            return gone;
        };
        let role = self
            .roles
            .get(role.as_ref())
            .cloned()
            .unwrap_or_else(|| role.as_ref().to_vec());
        // An element without a type is no element: it and what it holds are left out.
        if role.is_empty() {
            return gone;
        }
        fagus_dom::budget::check_time_now();
        fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, 256);
        let page = own_page.or(page);
        let mut node = Node {
            role,
            entries: Vec::new(),
            id: dict
                .get::<hayro_syntax::object::String<'_>>(b"ID")
                .map(|id| id.as_bytes().to_vec()),
            kids: Vec::new(),
            kept: false,
        };
        let (mut content, mut kept, mut needed) = (false, false, false);
        if let Some(item) = dict.get_raw::<Object<'_>>(b"K") {
            for item in items(self.pdf, item) {
                let copied = self.kid(item, page, depth + 1, visited);
                content |= copied.content;
                kept |= copied.kept;
                needed |= copied.needed;
                node.kids.extend(copied.kid);
            }
        }
        node.kept = kept;
        // An element whose content is all on pages the run leaves out is left out, but for a
        // heading, which stays empty with the elements around it, so that the levels of the
        // headings go on in order, and for the parts of a table, which keeps the rows of the
        // pages taken and those that cells of them span from before (see `trim_rows`).
        let role = self.stands_for(&node.role);
        let heading = matches!(role, b"H" | b"H1" | b"H2" | b"H3" | b"H4" | b"H5" | b"H6");
        let table_part = matches!(role, b"TR" | b"TH" | b"TD" | b"THead" | b"TBody" | b"TFoot");
        if content && !kept && !needed && !heading && !table_part {
            return Copied {
                kid: None,
                content,
                kept,
                needed,
            };
        }
        let needed = kept || needed || heading;
        for key in dict.keys() {
            let key = key.as_ref();
            if matches!(
                key,
                b"Type" | b"S" | b"P" | b"K" | b"Pg" | b"ID" | b"Ref" | b"NS" | b"AF" | b"C"
            ) {
                continue;
            }
            let Some(value) = dict.get::<Object<'_>>(key) else {
                continue;
            };
            let mut written = String::new();
            objects::direct(&mut written, self.pdf, &value, objects::DEPTH);
            node.entries.push((key.to_vec(), written));
        }
        if let Some(classes) = self.classes(&dict) {
            node.entries.push((b"C".to_vec(), classes));
        }
        if self.stands_for(&node.role) == b"Table" {
            self.trim_table(&mut node);
        }
        Copied {
            kid: Some(Kid::Node(node)),
            content,
            kept,
            needed,
        }
    }

    /// Keeps of the rows of `table` (directly in it, or in its head, bodies and foot) those from
    /// the first to the last with content on the pages of the run, and those before that a cell
    /// of them spans from, as rows of empty cells; the `RowSpan` of a cell that reaches past the
    /// last row kept is shortened. A head, body or foot without rows goes.
    fn trim_table(&self, table: &mut Node) {
        let is_section = |kid: &Kid| matches!(kid, Kid::Node(node) if matches!(self.stands_for(&node.role), b"THead" | b"TBody" | b"TFoot"));
        if table.kids.iter().any(is_section) {
            for kid in &mut table.kids {
                if let Kid::Node(section) = kid
                    && matches!(self.stands_for(&section.role), b"THead" | b"TBody" | b"TFoot")
                {
                    let kids = std::mem::take(&mut section.kids);
                    section.kids = self.trim_rows(kids);
                }
            }
            table.kids.retain(|kid| match kid {
                Kid::Node(section) if is_section(kid) => section
                    .kids
                    .iter()
                    .any(|row| matches!(row, Kid::Node(row) if self.stands_for(&row.role) == b"TR")),
                _ => true,
            });
        } else {
            let kids = std::mem::take(&mut table.kids);
            table.kids = self.trim_rows(kids);
        }
    }

    /// The kids of a table or a part of it with the rows `trim_table` keeps.
    fn trim_rows(&self, kids: Vec<Kid>) -> Vec<Kid> {
        let is_row = |kid: &Kid| matches!(kid, Kid::Node(node) if self.stands_for(&node.role) == b"TR");
        let rows: Vec<usize> = (0..kids.len()).filter(|&index| is_row(&kids[index])).collect();
        let kept: Vec<usize> = (0..rows.len())
            .filter(|&row| matches!(&kids[rows[row]], Kid::Node(node) if node.kept))
            .collect();
        let (Some(&first), Some(&last)) = (kept.first(), kept.last()) else {
            return kids.into_iter().filter(|kid| !is_row(kid)).collect();
        };
        let span = |row: usize| match &kids[rows[row]] {
            Kid::Node(node) => node
                .kids
                .iter()
                .filter_map(|cell| match cell {
                    Kid::Node(cell) => Some(row_span(cell)),
                    _ => None,
                })
                .max()
                .unwrap_or(1),
            _ => 1,
        };
        let mut first = first;
        for row in (0..first).rev() {
            if row + span(row) > first {
                first = row;
            }
        }
        let (first_kid, last_kid) = (rows[first], rows[last]);
        let mut row = 0;
        let mut out = Vec::with_capacity(kids.len());
        for (index, mut kid) in kids.into_iter().enumerate() {
            if !is_row(&kid) {
                out.push(kid);
                continue;
            }
            row += 1;
            if index < first_kid || index > last_kid {
                continue;
            }
            let left = last + 2 - row;
            if let Kid::Node(node) = &mut kid {
                for cell in &mut node.kids {
                    let Kid::Node(cell) = cell else { continue };
                    for (key, value) in &mut cell.entries {
                        if key == b"A" {
                            *value = clamp_row_span(value, left);
                        }
                    }
                }
            }
            out.push(kid);
        }
        out
    }

    /// The `/C` of an element without the classes that are dropped.
    fn classes(&self, dict: &Dict<'a>) -> Option<String> {
        let value = dict.get::<Object<'_>>(b"C")?;
        let mut out = String::from("[");
        let mut add = |item: Object<'_>| match item {
            Object::Name(name) if !self.classes.contains(name.as_ref()) => {
                objects::name(&mut out, name.as_ref());
            }
            Object::Number(revision) => {
                out.push(' ');
                objects::number(&mut out, revision.as_f64());
                out.push(' ');
            }
            _ => {}
        };
        match value {
            Object::Array(items) => {
                for item in items.iter::<Object<'_>>() {
                    add(item);
                }
            }
            item => add(item),
        }
        out.push(']');
        (out != "[]").then_some(out)
    }
}

/// The `RowSpan` of a cell, 1 if it has none.
fn row_span(cell: &Node) -> usize {
    cell.entries
        .iter()
        .filter(|(key, _)| key == b"A")
        .filter_map(|(_, value)| {
            let at = value.find("/RowSpan ")? + "/RowSpan ".len();
            let digits: String = value[at..].chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().ok()
        })
        .max()
        .unwrap_or(1)
        .clamp(1, 1 << 16)
}

/// Attributes (`/A`, as written) with each `RowSpan` larger than `left` made `left`.
fn clamp_row_span(attributes: &str, left: usize) -> String {
    let mut out = String::with_capacity(attributes.len());
    let mut rest = attributes;
    while let Some(at) = rest.find("/RowSpan ") {
        let (before, after) = rest.split_at(at + "/RowSpan ".len());
        out.push_str(before);
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        match after[..digits].parse::<usize>() {
            Ok(span) if span > left => {
                let _ = write!(out, "{left}");
            }
            _ => out.push_str(&after[..digits]),
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// The items of `/K`: an array's, or the one value.
fn items<'a>(pdf: &'a Pdf, item: MaybeRef<Object<'a>>) -> Vec<MaybeRef<Object<'a>>> {
    let array = match &item {
        MaybeRef::NotRef(Object::Array(array)) => Some(array.clone()),
        MaybeRef::Ref(reference) => match pdf.xref().get::<Object<'_>>((*reference).into()) {
            Some(Object::Array(array)) => Some(array),
            _ => None,
        },
        MaybeRef::NotRef(_) => None,
    };
    match array {
        Some(array) => array.raw_iter().collect(),
        None => vec![item],
    }
}

/// Writes the copied elements into the merged PDF.
struct Writer<'u, 'p> {
    update: &'u mut Update<'p>,
    /// The numbers of the pages of the merged PDF.
    pages: &'u [u32],
    /// For each page of the merged PDF, the element of each MCID.
    marked: Vec<BTreeMap<i64, u32>>,
    /// The link annotations elements refer to, and the elements.
    annotations: Vec<(u32, u32)>,
    /// The link annotations an element refers to already.
    claimed: HashSet<u32>,
    /// The IDs of the elements, unique.
    ids: BTreeMap<Vec<u8>, u32>,
    /// The suffix each ID that came more than once got last.
    suffixes: HashMap<Vec<u8>, u32>,
}

impl Writer<'_, '_> {
    /// Writes `node` with the parent `parent`; returns its number. Marked content or a link that
    /// an element written before has already is left out of it: each belongs to one element.
    fn write(&mut self, node: Node, parent: u32) -> u32 {
        fagus_dom::budget::check_time_now();
        let number = self.update.reserve();
        let kids: Vec<Kid> = node
            .kids
            .into_iter()
            .filter(|kid| match *kid {
                Kid::Marked { page, mcid } => match self.marked[page].entry(mcid) {
                    std::collections::btree_map::Entry::Occupied(_) => false,
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(number);
                        true
                    }
                },
                Kid::Annotation {
                    number: annotation, ..
                } => {
                    let first = self.claimed.insert(annotation);
                    if first {
                        self.annotations.push((annotation, number));
                    }
                    first
                }
                Kid::Node(_) => true,
            })
            .collect();
        let mut body = String::from("<</Type/StructElem/S");
        objects::name(&mut body, &node.role);
        let _ = write!(body, "/P {parent} 0 R");
        let content_page = kids.iter().find_map(|kid| match kid {
            Kid::Marked { page, .. } | Kid::Annotation { page, .. } => Some(*page),
            Kid::Node(_) => None,
        });
        if let Some(page) = content_page {
            let _ = write!(body, "/Pg {} 0 R", self.pages[page]);
        }
        for (key, value) in &node.entries {
            objects::name(&mut body, key);
            body.push(' ');
            body.push_str(value);
        }
        if let Some(mut id) = node.id {
            // Unique: a PDF taken twice has its IDs twice. Each ID counts on from the suffix it
            // got last, so that many copies of one take no longer than as many IDs.
            if self.ids.contains_key(&id) {
                let base = id.clone();
                let count = self.suffixes.entry(base.clone()).or_insert(1);
                loop {
                    *count += 1;
                    id.clone_from(&base);
                    id.extend_from_slice(format!("-{count}").as_bytes());
                    if !self.ids.contains_key(&id) {
                        break;
                    }
                }
            }
            body.push_str("/ID");
            objects::string(&mut body, &id);
            self.ids.insert(id, number);
        }
        body.push_str("/K[");
        for kid in kids {
            match kid {
                Kid::Marked { page, mcid } => {
                    if Some(page) == content_page {
                        let _ = write!(body, "{mcid} ");
                    } else {
                        let _ = write!(body, "<</Type/MCR/Pg {} 0 R/MCID {mcid}>>", self.pages[page]);
                    }
                }
                Kid::Annotation {
                    page,
                    number: annotation,
                } => {
                    let _ = write!(
                        body,
                        "<</Type/OBJR/Pg {} 0 R/Obj {annotation} 0 R>>",
                        self.pages[page]
                    );
                }
                Kid::Node(kid) => {
                    let kid = self.write(kid, number);
                    let _ = write!(body, "{kid} 0 R ");
                }
            }
        }
        body.push_str("]>>");
        fagus_dom::budget::charge(fagus_dom::budget::Kind::Resources, body.len() as u64);
        self.update.set(number, body.into_bytes());
        number
    }
}
