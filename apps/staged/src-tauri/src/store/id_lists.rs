//! A list of ids bound to one statement, for the reads that answer for a
//! set of rows under one reader instead of one read per row.

/// The most ids one statement is given. A longer list is read in pieces of
/// this size, on the same connection: SQLite allows 32,766 bound values in
/// a statement, and a list that long would be a statement text of the same
/// length to parse.
pub(super) const IDS_PER_STATEMENT: usize = 500;

/// The ids of `ids`, each once, in the order first given.
pub(super) fn distinct(ids: &[String]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    ids.iter()
        .map(String::as_str)
        .filter(|id| seen.insert(*id))
        .collect()
}

/// `?, ?, ?`: one placeholder per id, for an `IN (…)` list.
pub(super) fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_keeps_the_first_of_each_id_in_order() {
        let ids = ["b", "a", "b", "c", "a"].map(String::from);
        assert_eq!(distinct(&ids), vec!["b", "a", "c"]);
        assert_eq!(distinct(&[]), Vec::<&str>::new());
    }

    #[test]
    fn placeholders_has_one_per_id() {
        assert_eq!(placeholders(1), "?");
        assert_eq!(placeholders(3), "?, ?, ?");
    }
}
