//! The chat index (issue 56): full-text search over what saved chats said.
//!
//! Part of the store (`impl Store` continues here). `chat_index` is an FTS5 table **derived** from
//! `messages`: it is never the source of truth, [`Store::rebuild_chat_index`] makes it again from
//! the messages at any time, and the program keeps it current as messages are saved. One row per
//! usable message that has text; a compaction summary is already such a message (the first one of
//! the chat it starts), so it is found too. Raw `calls` rows are not indexed (they are the whole
//! request resent each time, so nearly all duplicate text), and a long text is cut so one big tool
//! output cannot bury the rest.

use rusqlite::{Connection, params};

use crate::store::{Store, StoreError};

/// The most characters of a user or assistant message that are indexed.
pub const MAX_TEXT_CHARS: usize = 4_000;
/// The most characters of a tool result that are indexed (tool output is most of the bytes and
/// least of the meaning).
pub const MAX_TOOL_CHARS: usize = 2_000;
/// The most hits one search returns.
pub const MAX_HITS: usize = 20;
/// The most words of a query that are used.
const MAX_WORDS: usize = 12;

/// The tables that belong to the index: `chat_index` and the shadow tables FTS5 keeps beside it.
/// Code that walks every table (the wipe, the schema page) leaves them out: the index is rebuilt
/// from `messages`, never copied.
pub fn is_index_table(name: &str) -> bool {
    name == "chat_index" || name.starts_with("chat_index_")
}

/// One hit of [`Store::search_chats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatHit {
    pub session_id: i64,
    pub turn: i64,
    pub role: String,
    /// The chat's title, when it has one.
    pub title: String,
    /// The day the message was saved, `YYYY-MM-DD` (UTC).
    pub day: String,
    /// The matching words around the match, one line, the words marked with `[` and `]`.
    pub excerpt: String,
}

/// The characters of `text` that are indexed for a message of `role`.
fn indexed(role: &str, text: &str) -> String {
    let limit = if role == "tool" {
        MAX_TOOL_CHARS
    } else {
        MAX_TEXT_CHARS
    };
    text.chars().take(limit).collect()
}

/// Adds a message to the index (called as the message is saved). Nothing without text.
pub(crate) fn index_message(
    conn: &Connection,
    session_id: i64,
    seq: i64,
    turn: i64,
    role: &str,
    text: Option<&str>,
) -> Result<(), StoreError> {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO chat_index (text, session_id, seq, turn, role) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![indexed(role, text), session_id, seq, turn, role],
    )?;
    Ok(())
}

/// Takes a whole turn out of the index (a turn that failed is not part of the chat).
pub(crate) fn unindex_turn(
    conn: &Connection,
    session_id: i64,
    turn: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM chat_index WHERE session_id = ?1 AND turn = ?2",
        params![session_id, turn],
    )?;
    Ok(())
}

/// Takes a whole chat out of the index.
pub(crate) fn unindex_session(conn: &Connection, session_id: i64) -> Result<(), StoreError> {
    conn.execute("DELETE FROM chat_index WHERE session_id = ?1", [session_id])?;
    Ok(())
}

/// Makes the index again from `messages`; says how many rows it holds. The caller decides about a
/// transaction.
pub(crate) fn rebuild(conn: &Connection) -> Result<usize, StoreError> {
    conn.execute("DELETE FROM chat_index", [])?;
    let added = conn.execute(
        "INSERT INTO chat_index (text, session_id, seq, turn, role) \
         SELECT substr(text, 1, CASE role WHEN 'tool' THEN ?1 ELSE ?2 END), session_id, seq, turn, role \
         FROM messages WHERE status = 'ok' AND text IS NOT NULL AND trim(text) <> '' \
         ORDER BY session_id, seq",
        params![MAX_TOOL_CHARS as i64, MAX_TEXT_CHARS as i64],
    )?;
    Ok(added)
}

/// Words that say nothing about which chat is meant. Left out of a query unless it is only these.
const STOP_WORDS: [&str; 40] = [
    "a", "an", "the", "and", "or", "of", "to", "in", "on", "at", "for", "with", "over", "from",
    "is", "are", "was", "were", "be", "it", "its", "this", "that", "these", "those", "which",
    "what", "who", "when", "where", "how", "why", "do", "did", "does", "i", "we", "you", "my",
    "our",
];

/// A query as an FTS5 match expression: each word quoted (so punctuation and words like `AND`
/// cannot change the meaning) and joined with OR, so a question matches the chats that hold most of
/// its words, the best first. Filler words (`the`, `which`, ...) are left out unless nothing else
/// is left. `None` when the query has no word.
fn match_expression(query: &str) -> Option<String> {
    let mut words: Vec<String> = Vec::new();
    for word in query.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        let word = word.to_lowercase();
        if !word.is_empty() && !words.contains(&word) {
            words.push(word);
        }
    }
    let meaningful: Vec<String> = words
        .iter()
        .filter(|w| !STOP_WORDS.contains(&w.as_str()))
        .cloned()
        .collect();
    let chosen = if meaningful.is_empty() {
        words
    } else {
        meaningful
    };
    if chosen.is_empty() {
        return None;
    }
    Some(
        chosen
            .iter()
            .take(MAX_WORDS)
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

impl Store {
    /// Makes the chat index again from the saved messages; says how many rows it holds.
    pub fn rebuild_chat_index(&mut self) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let rows = rebuild(&tx)?;
        tx.commit()?;
        Ok(rows)
    }

    /// The rows of the chat index.
    pub fn chat_index_rows(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM chat_index", [], |row| row.get(0))?)
    }

    /// Searches what saved chats said, best match first (BM25; a tool result counts a little less
    /// than something a person or the model wrote). At most `limit` hits, never more than
    /// [`MAX_HITS`].
    pub fn search_chats(&self, query: &str, limit: usize) -> Result<Vec<ChatHit>, StoreError> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(limit.clamp(1, MAX_HITS)).unwrap_or(MAX_HITS as i64);
        let mut statement = self.conn.prepare(
            "SELECT i.session_id, i.turn, i.role, COALESCE(s.title, ''), \
                    date(COALESCE(m.created_at, s.created_at), 'unixepoch'), \
                    snippet(chat_index, 0, '[', ']', '...', 24) \
             FROM chat_index i \
             JOIN sessions s ON s.id = i.session_id \
             LEFT JOIN messages m ON m.session_id = i.session_id AND m.seq = i.seq \
             WHERE chat_index MATCH ?1 \
             ORDER BY bm25(chat_index) + CASE i.role WHEN 'tool' THEN 1.0 ELSE 0.0 END, \
                      i.session_id DESC, i.seq \
             LIMIT ?2",
        )?;
        let rows = statement.query_map(params![expression, limit], |row| {
            let excerpt: String = row.get(5)?;
            Ok(ChatHit {
                session_id: row.get(0)?,
                turn: row.get(1)?,
                role: row.get(2)?,
                title: row.get(3)?,
                day: row.get(4)?,
                excerpt: excerpt.split_whitespace().collect::<Vec<_>>().join(" "),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_its_words_quoted_and_joined_with_or() {
        assert_eq!(
            match_expression("the ledger AND closing").as_deref(),
            Some("\"ledger\" OR \"closing\"")
        );
        // Punctuation cannot change the meaning of a query.
        assert_eq!(
            match_expression("ledger* (closed)").as_deref(),
            Some("\"ledger\" OR \"closed\"")
        );
    }

    #[test]
    fn filler_words_are_left_out_unless_the_query_is_only_them() {
        assert_eq!(
            match_expression("what is the ledger").as_deref(),
            Some("\"ledger\"")
        );
        assert_eq!(
            match_expression("what is the").as_deref(),
            Some("\"what\" OR \"is\" OR \"the\"")
        );
        assert_eq!(match_expression("   ...   "), None);
    }

    #[test]
    fn a_query_uses_at_most_the_first_twelve_words() {
        let many: Vec<String> = (0..20).map(|n| format!("word{n}")).collect();
        let expression = match_expression(&many.join(" ")).unwrap();
        assert_eq!(expression.split(" OR ").count(), MAX_WORDS);
    }

    #[test]
    fn a_tool_result_is_indexed_more_shortly_than_what_a_person_wrote() {
        let text = "x".repeat(MAX_TEXT_CHARS + 1);
        assert_eq!(indexed("user", &text).chars().count(), MAX_TEXT_CHARS);
        assert_eq!(indexed("tool", &text).chars().count(), MAX_TOOL_CHARS);
    }

    #[test]
    fn the_index_and_the_tables_fts5_keeps_beside_it_are_named() {
        assert!(is_index_table("chat_index"));
        assert!(is_index_table("chat_index_content"));
        assert!(!is_index_table("messages"));
    }
}
