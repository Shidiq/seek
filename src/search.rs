//! Phase-1 search: every term must be a substring of the file name (smart case).
//! Replaced by nucleo + the query language in phases 3-4.

use rayon::prelude::*;

use crate::index::Index;

pub struct Simple {
    terms: Vec<Vec<u8>>,
    ignore_case: bool,
}

impl Simple {
    pub fn new(terms: &[String]) -> Self {
        let ignore_case = terms.iter().all(|t| !t.chars().any(char::is_uppercase));
        let terms = terms
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| if ignore_case { t.to_lowercase() } else { t.clone() }.into_bytes())
            .collect();
        Simple { terms, ignore_case }
    }

    pub fn matches(&self, name: &[u8]) -> bool {
        self.terms.iter().all(|t| {
            if self.ignore_case {
                contains_ignore_case(name, t)
            } else {
                memchr::memmem::find(name, t).is_some()
            }
        })
    }

    /// Matching live entries, in index order.
    pub fn run(&self, index: &Index) -> Vec<u32> {
        (0..index.len() as u32)
            .into_par_iter()
            .with_min_len(4096)
            .filter(|&i| index.entry(i).is_live() && self.matches(index.name(i)))
            .collect()
    }
}

/// `needle` is already lowercase.
fn contains_ignore_case(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() {
        if hay.len() < needle.len() {
            return false;
        }
        let first = needle[0];
        let upper = first.to_ascii_uppercase();
        hay.windows(needle.len())
            .any(|w| (w[0] == first || w[0] == upper) && w.eq_ignore_ascii_case(needle))
    } else {
        String::from_utf8_lossy(hay).to_lowercase().as_bytes().windows(needle.len()).any(|w| w == needle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_case() {
        let s = Simple::new(&["spert".into()]);
        assert!(s.matches(b"SPERT-notes.md"));
        let s = Simple::new(&["Spert".into()]);
        assert!(!s.matches(b"spert.md"));
        assert!(s.matches(b"Spert.md"));
        let s = Simple::new(&["a".into(), "pdf".into()]);
        assert!(s.matches(b"data.PDF"));
        assert!(!s.matches(b"data.txt"));
        let s = Simple::new(&["é".into()]);
        assert!(s.matches("CAFÉ".as_bytes()));
    }
}
