//! A list of ids bound to one statement, for the reads that answer for a
//! set of rows under one reader instead of one read per row.

/// The most ids one statement is given. A longer list is read in pieces of
/// this size, on the same connection: SQLite allows 32,766 bound values in
/// a statement, and a list that long would be a statement text of the same
/// length to parse.
pub(super) const IDS_PER_STATEMENT: usize = 500;

/// The most ids one request from a client may name, for the commands that
/// answer for a set of rows (`get_session_wakeups`,
/// `list_child_sessions_by_parent`). A request that names more is refused
/// ([`check_id_count`]).
///
/// A list of ids is read under one reader, [`IDS_PER_STATEMENT`] to a
/// statement, so without a limit the length of the list is how long one
/// request holds a reader: a web request body may be tens of megabytes
/// (sized for an attached PDF), which is room for over a million ids and
/// thousands of statements. The one-row commands these stand in for could
/// not be asked for that.
///
/// The limit is four statements' worth, far more rows than a window shows.
/// A client that knows of more sessions than this asks in several requests,
/// each under the limit: the frontend's `MAX_KEYS_PER_REQUEST`
/// (`src/lib/shared/tickBatch.ts`) is this number, and a frontend test
/// reads it from here to keep the two the same.
pub const MAX_IDS_PER_REQUEST: usize = 2_000;

/// Refuse a client's list of `count` ids if it is longer than
/// [`MAX_IDS_PER_REQUEST`], naming the argument (`what`) and the limit.
///
/// The count is of the ids as sent, repeats included: it is the request
/// that is being held to a size, and counting costs nothing. Call it before
/// the list reaches the store, so a refused request takes no reader.
pub fn check_id_count(what: &str, count: usize) -> Result<(), String> {
    if count > MAX_IDS_PER_REQUEST {
        return Err(format!(
            "{what} names {count} ids; one request may name at most {MAX_IDS_PER_REQUEST}. \
             Ask in several requests."
        ));
    }
    Ok(())
}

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
    fn a_list_is_refused_only_past_the_limit() {
        assert_eq!(check_id_count("sessionIds", 0), Ok(()));
        assert_eq!(check_id_count("sessionIds", MAX_IDS_PER_REQUEST), Ok(()));
        let refused = check_id_count("sessionIds", MAX_IDS_PER_REQUEST + 1).unwrap_err();
        assert!(
            refused.contains("sessionIds")
                && refused.contains(&(MAX_IDS_PER_REQUEST + 1).to_string())
                && refused.contains(&format!("at most {MAX_IDS_PER_REQUEST}")),
            "{refused}"
        );
        // A whole number of statements, so a full request wastes none.
        assert_eq!(MAX_IDS_PER_REQUEST % IDS_PER_STATEMENT, 0);
    }

    #[test]
    fn placeholders_has_one_per_id() {
        assert_eq!(placeholders(1), "?");
        assert_eq!(placeholders(3), "?, ?, ?");
    }
}
