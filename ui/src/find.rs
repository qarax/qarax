//! Finds names by what someone types of them.

use std::ops::Range;

/// How a query matches a name, the best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// It is the name.
    Whole,
    /// The name starts with it.
    Start,
    /// A later word of the name does.
    Word,
    /// It's inside a word.
    Inside,
    /// The name only has its letters in order, spread over this many.
    Scattered(usize),
}

/// An item whose name matched.
pub struct Found<T> {
    pub item: T,
    /// Where in the name the query's letters are, in bytes.
    pub at: Vec<Range<usize>>,
}

/// The items whose names match `query`, the best matches first and equal
/// ones in the order given. Case and spaces don't count: "web 2" finds web-2.
/// An empty query finds every item.
pub fn find<'a, T>(query: &str, items: impl IntoIterator<Item = (T, &'a str)>) -> Vec<Found<T>> {
    let query: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    let mut found: Vec<(Rank, Found<T>)> = items
        .into_iter()
        .filter_map(|(item, name)| {
            let (rank, at) = matched(&query, name)?;
            Some((rank, Found { item, at }))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, found)| found).collect()
}

fn matched(query: &[char], name: &str) -> Option<(Rank, Vec<Range<usize>>)> {
    let letters: Vec<(usize, char)> = name.char_indices().collect();
    let together = letters
        .windows(query.len().max(1))
        .enumerate()
        .filter(|(_, window)| query.iter().zip(*window).all(|(q, (_, c))| same(*q, *c)))
        .map(|(start, _)| {
            let rank = match start {
                0 if query.len() == letters.len() => Rank::Whole,
                0 => Rank::Start,
                _ if !letters[start - 1].1.is_alphanumeric() => Rank::Word,
                _ => Rank::Inside,
            };
            (rank, (start..start + query.len()).collect())
        })
        .min_by_key(|(rank, _): &(Rank, Vec<usize>)| *rank);
    let (rank, places) = together.or_else(|| {
        let mut places = Vec::with_capacity(query.len());
        for q in query {
            let from = places.last().map_or(0, |last| last + 1);
            let next = letters[from..].iter().position(|(_, c)| same(*q, *c))?;
            places.push(from + next);
        }
        let spread = places.last()? - places.first()?;
        Some((Rank::Scattered(spread), places))
    })?;
    let at = places
        .into_iter()
        .map(|place| {
            let (start, c) = letters[place];
            start..start + c.len_utf8()
        })
        .collect();
    Some((rank, at))
}

fn same(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(query: &str, names: &[&'static str]) -> Vec<&'static str> {
        find(query, names.iter().map(|name| (*name, *name)))
            .into_iter()
            .map(|found| found.item)
            .collect()
    }

    #[test]
    fn better_matches_come_first() {
        assert_eq!(
            names(
                "web",
                &[
                    "w-e-b",
                    "warehouse-b",
                    "cobweb",
                    "db",
                    "old-web",
                    "web-2",
                    "web"
                ]
            ),
            ["web", "web-2", "old-web", "cobweb", "w-e-b", "warehouse-b"]
        );
    }

    #[test]
    fn a_name_is_ranked_by_its_best_place() {
        assert_eq!(names("a", &["cab-a", "ba"]), ["cab-a", "ba"]);
    }

    #[test]
    fn case_and_spaces_do_not_count() {
        assert_eq!(names("WEB 2", &["web-1", "web-2"]), ["web-2"]);
    }

    #[test]
    fn an_empty_query_finds_everything_in_order() {
        assert_eq!(names(" ", &["b", "a", "ab"]), ["b", "a", "ab"]);
    }

    #[test]
    fn the_matched_letters_are_byte_ranges_of_the_name() {
        let name = "café-über-1";
        let found = find("fü1", [((), name)]);
        let letters: Vec<&str> = found[0].at.iter().map(|at| &name[at.clone()]).collect();
        assert_eq!(letters, ["f", "ü", "1"]);
    }
}
