use anyhow::Result;
use rusqlite::{Connection, params};

use super::{FileRow, Node, Store, millis};
use crate::core::event::{Item, ItemKind};

impl Store {
    /// Insert or replace nodes in one transaction
    pub fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for n in nodes {
            put_node(&tx, n)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Add items and their full text in one transaction
    ///
    /// An item with the same node and seq replaces the stored one
    pub fn append_items(&mut self, items: &[Item]) -> Result<()> {
        let tx = self.conn.transaction()?;
        put_items(&tx, items)?;
        tx.commit()?;
        Ok(())
    }

    /// Store a node, new items after the stored ones and the file row in one transaction
    pub fn append_session(&mut self, node: &Node, items: &[Item], file: &FileRow) -> Result<()> {
        let tx = self.conn.transaction()?;
        put_items(&tx, items)?;
        put_node(&tx, node)?;
        put_file(&tx, file)?;
        tx.commit()?;
        Ok(())
    }

    /// Store a node, all its items and the file row in one transaction
    ///
    /// The items the node had before are deleted first, with their full text.
    pub fn replace_session(&mut self, node: &Node, items: &[Item], file: &FileRow) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM items_fts WHERE rowid IN (SELECT id FROM items WHERE node = ?1)",
            [&node.id],
        )?;
        tx.execute("DELETE FROM items WHERE node = ?1", [&node.id])?;
        put_items(&tx, items)?;
        put_node(&tx, node)?;
        put_file(&tx, file)?;
        tx.commit()?;
        Ok(())
    }

    /// Record how far a file was read
    pub fn set_file(&mut self, file: &FileRow) -> Result<()> {
        put_file(&self.conn, file)
    }

    /// Delete the files, nodes and items of a provider so its files are read again
    pub fn delete_provider(&mut self, provider: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM items_fts WHERE rowid IN
                (SELECT id FROM items WHERE node IN (SELECT id FROM nodes WHERE provider = ?1))",
            [provider],
        )?;
        tx.execute(
            "DELETE FROM items WHERE node IN (SELECT id FROM nodes WHERE provider = ?1)",
            [provider],
        )?;
        tx.execute("DELETE FROM nodes WHERE provider = ?1", [provider])?;
        tx.execute("DELETE FROM files WHERE provider = ?1", [provider])?;
        tx.commit()?;
        Ok(())
    }
}

/// Insert or replace one node
fn put_node(conn: &Connection, n: &Node) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO nodes (id, session, parent, kind, provider, project, cwd, title, first_prompt,
            model, effort, state, start, last, tokens_input, tokens_output, tokens_cache_read,
            tokens_cache_write, tools, edited)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
    )?
    .execute(params![
        n.id,
        n.session,
        n.parent,
        n.kind,
        n.provider,
        n.project,
        n.cwd,
        n.title,
        n.first_prompt,
        n.model,
        n.effort,
        n.state,
        n.start,
        n.last,
        n.tokens.input as i64,
        n.tokens.output as i64,
        n.tokens.cache_read as i64,
        n.tokens.cache_write as i64,
        n.tools as i64,
        n.edited as i64,
    ])?;
    Ok(())
}

/// Insert or replace items and their full text
fn put_items(conn: &Connection, items: &[Item]) -> Result<()> {
    let mut forget = conn
        .prepare_cached("DELETE FROM items_fts WHERE rowid IN (SELECT id FROM items WHERE node = ?1 AND seq = ?2)")?;
    let mut insert = conn.prepare_cached(
        "INSERT OR REPLACE INTO items (node, seq, at, kind, name, line, text, source_file, source_offset)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    let mut index = conn.prepare_cached("INSERT INTO items_fts (rowid, text) VALUES (?1, ?2)")?;
    for item in items {
        forget.execute(params![item.node, item.seq as i64])?;
        insert.execute(params![
            item.node,
            item.seq as i64,
            item.at.map(millis),
            kind_code(item.kind),
            item.name,
            item.line,
            item.text,
            item.source.file.to_string_lossy(),
            item.source.offset as i64,
        ])?;
        index.execute(params![conn.last_insert_rowid(), item.text])?;
    }
    Ok(())
}

/// Insert or replace one file row
fn put_file(conn: &Connection, file: &FileRow) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO files (path, provider, size, mtime, offset, parser_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            file.path,
            file.provider,
            file.size as i64,
            file.mtime,
            file.offset as i64,
            file.parser_version
        ],
    )?;
    Ok(())
}

/// The stored code of an item kind
fn kind_code(kind: ItemKind) -> i64 {
    match kind {
        ItemKind::Prompt => 0,
        ItemKind::Reply => 1,
        ItemKind::Tool => 2,
    }
}
