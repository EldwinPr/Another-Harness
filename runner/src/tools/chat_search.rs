//! `search_chats` (issue 56): the model searches what earlier saved chats said.
//!
//! Read-only, so it never asks. Like the glossary tools it opens its own connection to the
//! database (WAL mode, so it does not get in the chat's way).

use std::path::PathBuf;

use kernel::ToolSpec;
use serde::Deserialize;

use super::Tool;
use crate::store::Store;
use crate::store_chat_index::MAX_HITS;

const SCHEMA: &str = r#"{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer"}},"required":["query"]}"#;

/// The hits returned when the model gives no limit.
const DEFAULT_HITS: usize = 8;

/// `search_chats` over the database at `db`.
pub fn search_chats_tool(db: impl Into<PathBuf>) -> Box<dyn Tool> {
    Box::new(SearchChats {
        spec: ToolSpec::new(
            "search_chats",
            "Search earlier saved chats for words. Gives the best matches: chat, turn, date, excerpt.",
            SCHEMA,
        )
        .expect("the schema constant is valid JSON"),
        db: db.into(),
    })
}

#[derive(Deserialize)]
struct Args {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

struct SearchChats {
    spec: ToolSpec,
    db: PathBuf,
}

impl SearchChats {
    fn search(&self, arguments: &str) -> Result<String, String> {
        let args: Args = serde_json::from_str(arguments)
            .map_err(|e| format!("error: invalid arguments: {e}"))?;
        let store =
            Store::open(&self.db).map_err(|e| format!("error: cannot open the chat index: {e}"))?;
        let limit = args.limit.unwrap_or(DEFAULT_HITS).clamp(1, MAX_HITS);
        let hits = store
            .search_chats(&args.query, limit)
            .map_err(|e| format!("error: {e}"))?;
        if hits.is_empty() {
            return Ok(format!("no saved chat mentions '{}'", args.query.trim()));
        }
        let lines: Vec<String> = hits
            .iter()
            .map(|h| {
                let title = if h.title.is_empty() {
                    String::new()
                } else {
                    format!(" \"{}\"", h.title)
                };
                format!(
                    "chat {}{title} turn {} {} ({}): {}",
                    h.session_id, h.turn, h.role, h.day, h.excerpt
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }
}

impl Tool for SearchChats {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn run(&self, arguments: &str) -> String {
        self.search(arguments).unwrap_or_else(|text| text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Kind, NewSession};
    use crate::tools::testutil::Scratch;
    use kernel::RouterOptions;

    /// A database with one saved chat that says `text`, indexed as saving it would.
    fn saved_chat(dir: &Scratch, text: &str) -> PathBuf {
        let db = dir.path().join("harness.db");
        let mut store = Store::open(&db).unwrap();
        let router = RouterOptions::default();
        let id = store
            .create_session(&NewSession {
                kind: Kind::Worker,
                model: "m",
                base_url: "u",
                router: &router,
                system_prompt: "s",
                cwd: "/p",
                profile: None,
                parent_id: None,
            })
            .unwrap();
        store.conn().execute(
            "INSERT INTO messages (session_id, seq, turn, role, json, text, status, created_at) \
             VALUES (?1, 0, 1, 'user', '{}', ?2, 'ok', 5)",
            rusqlite::params![id, text],
        )
        .unwrap();
        store.rebuild_chat_index().unwrap();
        db
    }

    #[test]
    fn a_saved_chat_is_found_by_its_words_and_the_line_says_where() {
        let dir = Scratch::new("chat-search-tool");
        let db = saved_chat(&dir, "the ledger is closed at the monthly turn");
        let tool = search_chats_tool(&db);
        let said = tool.run(r#"{"query":"ledger","limit":3}"#);
        assert!(said.starts_with("chat 1 turn 1 user ("), "{said}");
        assert!(said.contains("[ledger]"), "{said}");
    }

    #[test]
    fn a_query_that_is_in_no_chat_says_so() {
        let dir = Scratch::new("chat-search-none");
        let db = saved_chat(&dir, "the ledger is closed");
        let said = search_chats_tool(&db).run(r#"{"query":"invoices"}"#);
        assert_eq!(said, "no saved chat mentions 'invoices'");
    }

    #[test]
    fn bad_arguments_come_back_as_text() {
        let dir = Scratch::new("chat-search-bad");
        let db = saved_chat(&dir, "the ledger is closed");
        let said = search_chats_tool(&db).run(r#"{"q":"ledger"}"#);
        assert!(said.starts_with("error: invalid arguments"), "{said}");
    }
}
