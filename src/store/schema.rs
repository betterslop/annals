use anyhow::Result;
use rusqlite::Connection;

/// Schema version kept in `user_version`
const VERSION: i64 = 3;

/// Create the tables, or drop and recreate them when the stored version differs
///
/// The store is a cache of the session files, so a rebuild loses nothing
pub fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == VERSION {
        return Ok(());
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS items_fts;
         DROP TABLE IF EXISTS items;
         DROP TABLE IF EXISTS nodes;
         DROP TABLE IF EXISTS files;
         CREATE TABLE files (
             path TEXT PRIMARY KEY,
             provider TEXT NOT NULL,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             offset INTEGER NOT NULL,
             parser_version INTEGER NOT NULL
         );
         CREATE INDEX files_provider ON files(provider);
         CREATE TABLE nodes (
             id TEXT PRIMARY KEY,
             session TEXT NOT NULL,
             parent TEXT,
             kind TEXT NOT NULL,
             provider TEXT NOT NULL,
             project TEXT NOT NULL,
             cwd TEXT NOT NULL,
             title TEXT NOT NULL,
             first_prompt TEXT NOT NULL,
             model TEXT NOT NULL,
             effort TEXT NOT NULL,
             state TEXT NOT NULL,
             start INTEGER NOT NULL,
             last INTEGER NOT NULL,
             tokens_input INTEGER NOT NULL,
             tokens_output INTEGER NOT NULL,
             tokens_cache_read INTEGER NOT NULL,
             tokens_cache_write INTEGER NOT NULL,
             tools INTEGER NOT NULL,
             edited INTEGER NOT NULL
         );
         CREATE INDEX nodes_session ON nodes(session);
         CREATE INDEX nodes_start ON nodes(start DESC);
         CREATE INDEX nodes_provider ON nodes(provider);
         CREATE TABLE items (
             id INTEGER PRIMARY KEY,
             node TEXT NOT NULL,
             seq INTEGER NOT NULL,
             at INTEGER,
             kind INTEGER NOT NULL,
             name TEXT NOT NULL,
             line TEXT NOT NULL,
             text TEXT NOT NULL,
             source_file TEXT NOT NULL,
             source_offset INTEGER NOT NULL,
             UNIQUE (node, seq)
         );
         CREATE VIRTUAL TABLE items_fts USING fts5(text, content='', contentless_delete=1, tokenize='trigram');",
    )?;
    conn.pragma_update(None, "user_version", VERSION)?;
    Ok(())
}
