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
}

pub(super) type Coverage = Vec<(u32, u32, u8)>;
type Entries = VecDeque<(TextKey, Rc<Coverage>)>;

/// Explicit glyph-coverage memoization cache.
///
/// Pure memoization (no observable state): the same key always yields
/// the same mask. Bounded to 128 entries. The process keeps one
/// render-thread instance below; tests and future owners construct
/// their own via `TextCache::default()`.
#[derive(Default)]
pub(super) struct TextCache {
    entries: RefCell<Entries>,
}

impl TextCache {
    pub fn get(&self, key: &TextKey) -> Option<Rc<Coverage>> {
        let cache = self.entries.borrow();
        cache
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, mask)| mask.clone())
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

pub(super) fn get(key: &TextKey) -> Option<Rc<Coverage>> {
    THREAD_CACHE.with(|cache| cache.get(key))
}

pub(super) fn insert(key: TextKey, mask: Coverage) -> Rc<Coverage> {
    THREAD_CACHE.with(|cache| cache.insert(key, mask))
}
