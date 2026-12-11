# Changelog

## 0.2.0

- Fewer bash approvals: `sed -n` with regex addresses, `ps`, bare `env` and `command -v` run
  without asking; `ls` runs without asking anywhere; a relative `cd` is free, with path
  operands after climbing out of the folder still asking; `tail -f`/`-F`/`--follow` now ask.
  "Always" for an outside path covers that exact command for the session only.
- Prompt input: pasted text keeps its line breaks (bracketed paste), Shift-Enter breaks the
  line instead of sending, and Enter sends on CR and LF terminals alike.
- The working box shows the current stage (`thinking…`, `running <tool>…`) with elapsed time;
  `/subagent` with no task offers a profile picker; bash call lines say `(free)` or
  `(asks first)`; an approved bash result tells the model it was approved.
- Token figures show the cache-hit percentage (`51,837 in (98%)`) in the full and short forms.
- Refreshing a provider's models also deletes fetched models the router no longer lists
  (hand-added, default and owner-deleted models are kept), and reports the removed count.

## 0.1.0

First release. Early software: the author's daily tool, with a large test suite (1,000+ tests, none
touch the network), few other users.

- A terminal chat agent assembled from system prompts, skills, personalities and profiles stored in
  a SQLite database, with a pure request builder (`kernel::assemble`).
- OpenRouter-style chat-completions and the Anthropic Messages API, with prompt-cache markers.
- File tools, `bash`, approval modes, plan mode, subagents, background commands, compaction.
- `--export`, `--import` (as a separate `--space` or `--merge`d) and `--wipe` move the whole database in and out, with a backup before anything is changed; the web page has a Data page for them.
- `--headless` runs one subagent from the command line and prints its chat id; `--continue` picks it up again, as does `delegate` with a `session_id`.
- Glossary, context entries, a local web page for editing the library and reviewing the inbox.
- MCP client (use other servers' tools) and MCP server (read-only, buffer-with-inbox, direct),
  with optional LLM or Jev deciders that suggest an answer for inbox entries.

Platforms: Linux x86_64 only (`.deb`, `.rpm`, `.tar.gz`). Windows is not supported yet, because
process handling in `bash`, `tasks` and `mcp` uses Unix-only APIs. macOS is untested.
