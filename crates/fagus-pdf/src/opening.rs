//! Opening PDF files with hayro-syntax within limits.
//!
//! hayro-syntax (0.7) resolves the page tree of a file as it opens it: recursively, each page
//! with a copy of the resources of every level above it. It does not notice a node that is its
//! own descendant through objects of an object stream, nor kids that several nodes share. A page
//! tree that refers to itself so makes it recurse until the stack overflows (which aborts the
//! process), with memory that grows with the square of the depth (gigabytes before the stack of
//! the main thread runs out, from a file of a few kilobytes); one of a few dozen nodes that each
//! list the next twice has billions of pages.
//!
//! Fagus cannot reach into that, but each object that hayro-syntax resolves it reads from the
//! data of the file. [`open`] hands it the data in a wrapper that, while the file opens, measures
//! at each read how deep the stack is and adds up the memory the reads stand for: a page tree
//! nested deeper than [`MAX_STACK`] of stack or whose pages take more than [`MAX_BYTES`] ends the
//! opening (by unwinding out of hayro-syntax, as the budget ends a render), and the memory needs
//! room in the budget as it grows.
//!
//! hayro-syntax 0.9 resolves the page tree without recursion, each object of it once, and with
//! the resources of the nearest level only; until krilla moves to it, this is needed.

use std::cell::Cell;
use std::panic::resume_unwind;
use std::sync::Arc;

use fagus_dom::budget::{self, Kind};
use hayro_syntax::{LoadPdfError, Pdf};

/// The most stack hayro-syntax may use below [`open`] as a file opens: about 300 levels of a
/// page tree in an optimized build (about 900 bytes each), where files have a handful.
const MAX_STACK: usize = 256 << 10;

/// The most memory the pages of a file may take as hayro-syntax holds them, also without a
/// budget: a million pages of a flat page tree, fewer of a deep one.
const MAX_BYTES: u64 = 1 << 30;

/// The memory a read of an object as a file opens stands for, besides the levels above it: a
/// page with its resources, about 1.6 KiB as measured. Each level of the page tree above it adds
/// about 90 bytes, a copy of its resources, for about 900 bytes of stack (an eighth of the depth
/// of the stack is counted).
const READ_BYTES: u64 = 2 << 10;

/// Why a file could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unopened {
    /// hayro-syntax could not open it.
    Load(LoadPdfError),
    /// hayro-syntax panicked as it opened it, as it does on a few broken encryption
    /// dictionaries (a key longer than its revision allows).
    Panicked,
    /// Its page tree is nested too deeply or has too many pages (see the module).
    PageTree,
}

/// A file being opened on this thread: where the stack was as the opening began, the memory the
/// reads of objects since stand for, and whether the page tree was too large.
#[derive(Clone, Copy)]
struct Opening {
    base: usize,
    bytes: u64,
    kind: Kind,
    too_large: bool,
}

thread_local! {
    static OPENING: Cell<Option<Opening>> = const { Cell::new(None) };
}

/// Where the stack is now.
#[inline(never)]
fn stack_position() -> usize {
    let marker = 0_u8;
    std::ptr::from_ref(std::hint::black_box(&marker)).addr()
}

/// The data of a PDF file as hayro-syntax reads it: each object it resolves, it reads through
/// [`AsRef::as_ref`].
struct Watched(Arc<Vec<u8>>);

impl AsRef<[u8]> for Watched {
    fn as_ref(&self) -> &[u8] {
        OPENING.with(|opening| {
            let Some(mut state) = opening.get().filter(|state| !state.too_large) else {
                return;
            };
            let depth = state.base.abs_diff(stack_position());
            state.bytes = state.bytes.saturating_add(READ_BYTES + depth as u64 / 8);
            if depth > MAX_STACK || state.bytes > MAX_BYTES {
                state.too_large = true;
                opening.set(Some(state));
                // Out of hayro-syntax to `fagus_css::guarded` in `open`, without the panic hook.
                resume_unwind(Box::new(Unopened::PageTree));
            }
            opening.set(Some(state));
            budget::ensure_room(state.kind, state.bytes);
            budget::check_time();
        });
        &self.0
    }
}

/// Puts back what was being opened before (nothing: one opening does not start another) when an
/// opening ends, also by unwinding.
struct Restore(Option<Opening>);

impl Drop for Restore {
    fn drop(&mut self) {
        OPENING.with(|opening| opening.set(self.0));
    }
}

/// The PDF file `data`, opened with `password` (none if empty) within the limits of the module.
/// The memory its pages take is charged to the budget as `kind` if `keep` (the file stays open
/// for the rest of the work); otherwise it only needs room in the budget.
pub(crate) fn open(data: &Arc<Vec<u8>>, password: &str, kind: Kind, keep: bool) -> Result<Pdf, Unopened> {
    let restore = Restore(OPENING.with(|opening| {
        opening.replace(Some(Opening {
            base: stack_position(),
            bytes: 0,
            kind,
            too_large: false,
        }))
    }));
    let opened = fagus_css::guarded(|| Pdf::new_with_password(Arc::new(Watched(Arc::clone(data))), password));
    let state = OPENING.with(Cell::get);
    drop(restore);
    if state.is_some_and(|state| state.too_large) {
        return Err(Unopened::PageTree);
    }
    let pdf = opened.ok_or(Unopened::Panicked)?.map_err(Unopened::Load)?;
    if keep && let Some(state) = state {
        budget::charge(kind, state.bytes);
    }
    Ok(pdf)
}
