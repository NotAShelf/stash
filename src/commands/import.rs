use std::io::{self, BufRead};

use crate::db::{ClipboardDb, Entry, SqliteClipboardDb, StashError, fnv_hash};

pub trait ImportCommand {
  /// Import clipboard entries from TSV format.
  fn import_tsv(
    &self,
    input: impl io::Read,
    max_items: u64,
  ) -> Result<(), StashError>;
}

impl ImportCommand for SqliteClipboardDb {
  fn import_tsv(
    &self,
    input: impl io::Read,
    max_items: u64,
  ) -> Result<(), StashError> {
    let reader = io::BufReader::new(input);
    // Decrement from one timestamp so imported rows keep their file order.
    let base_accessed = SqliteClipboardDb::now_millis();
    let mut imported: i64 = 0;
    for (lineno, line) in reader.lines().enumerate() {
      let line = line.map_err(|e| {
        StashError::Store(format!("failed to read line {lineno}: {e}").into())
      })?;
      let mut parts = line.splitn(2, '\t');
      let (Some(id_str), Some(val)) = (parts.next(), parts.next()) else {
        return Err(StashError::Store(
          format!("malformed tsv line {lineno}: {line:?}").into(),
        ));
      };

      let Ok(_id) = id_str.parse::<u64>() else {
        return Err(StashError::Store(
          format!("failed to parse id from line {lineno}: {id_str}").into(),
        ));
      };

      let entry = Entry {
        contents: val.as_bytes().to_vec(),
        mime:     crate::mime::detect_mime(val.as_bytes()),
      };

      let hash = fnv_hash(&entry.contents);
      let accessed = base_accessed - imported;
      self
        .conn
        .execute(
          "INSERT INTO clipboard (contents, mime, content_hash, \
           last_accessed) VALUES (?1, ?2, ?3, ?4)",
          rusqlite::params![entry.contents, entry.mime, hash, accessed],
        )
        .map_err(|e| {
          StashError::Store(
            format!("failed to insert entry at line {lineno}: {e}").into(),
          )
        })?;
      imported += 1;
    }

    log::info!("imported {imported} records from tsv into sqlite database");

    // Trim database to max_items after import
    self.trim_db(max_items)?;
    log::info!("trimmed clipboard database to max_items = {max_items}");

    Ok(())
  }
}
