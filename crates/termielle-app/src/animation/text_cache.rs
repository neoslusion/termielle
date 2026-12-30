//! Bounded per-render-thread glyph coverage cache; position and ink are not raster inputs.
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Centre,
    Right,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TextKey {
    pub text: String,
    pub width: u32,
    pub height: u32,
    pub font_size: i32,
    pub bold: bool,
    pub align: Align,
    pub label: bool,
    /// Empty is the shell's own font.
    pub family: String,
    /// The `dwrite::Style`, 0 for none.
    pub style: u32,
}

pub(super) type Coverage = Vec<(u16, u16, u8)>;
type Entries = VecDeque<(TextKey, Rc<Coverage>)>;

/// Explicit glyph-coverage memoization cache.
///
/// Pure memoization (no observable state): the same key always yields
/// the same mask. Bounded to 128 entries with LRU promotion on hit.
#[derive(Default)]
pub(super) struct TextCache {
    entries: RefCell<Entries>,
}

impl TextCache {
    #[allow(clippy::too_many_arguments)]
    pub fn get(
        &self,
        text: &str,
        width: u32,
        height: u32,
        font_size: i32,
        bold: bool,
        align: Align,
        label: bool,
        family: &str,
        style: u32,
    ) -> Option<Rc<Coverage>> {
        let mut cache = self.entries.borrow_mut();
        let pos = cache.iter().position(|(k, _)| {
            k.width == width
                && k.height == height
                && k.font_size == font_size
                && k.bold == bold
                && k.align == align
                && k.label == label
                && k.family == family
                && k.style == style
                && k.text == text
        })?;
        let entry = cache.remove(pos)?;
        let mask = entry.1.clone();
        cache.push_front(entry);
        Some(mask)
    }

    pub fn insert(&self, key: TextKey, mask: Coverage) -> Rc<Coverage> {
        let mask = Rc::new(mask);
        let mut cache = self.entries.borrow_mut();
        if cache.len() == 128 {
            cache.pop_back();
        }
        cache.push_front((key, mask.clone()));
        mask
    }
}

thread_local! {
    static THREAD_CACHE: TextCache = const { TextCache { entries: RefCell::new(VecDeque::new()) } };
}

#[allow(clippy::too_many_arguments)]
pub(super) fn get(
    text: &str,
    width: u32,
    height: u32,
    font_size: i32,
    bold: bool,
    align: Align,
    label: bool,
    family: &str,
    style: u32,
) -> Option<Rc<Coverage>> {
    THREAD_CACHE.with(|cache| {
        cache.get(
            text, width, height, font_size, bold, align, label, family, style,
        )
    })
}

pub(super) fn insert(key: TextKey, mask: Coverage) -> Rc<Coverage> {
    THREAD_CACHE.with(|cache| cache.insert(key, mask))
}
