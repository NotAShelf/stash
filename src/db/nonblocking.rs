use std::path::PathBuf;

use crate::db::{ClipboardDb, ExpiryState, SqliteClipboardDb, StashError};

/// Async wrapper for database operations that runs blocking operations
/// on a thread pool to avoid blocking the async runtime. Since
/// [`rusqlite::Connection`] is not Send, we store the database path and open a
/// new connection for each operation.
#[derive(Clone)]
pub struct AsyncClipboardDb {
  db_path: PathBuf,
}

impl AsyncClipboardDb {
  pub fn new(db_path: PathBuf) -> Self {
    Self { db_path }
  }

  #[expect(clippy::too_many_arguments)]
  pub async fn store_entry(
    &self,
    data: Vec<u8>,
    max_dedupe_search: u64,
    max_items: u64,
    excluded_apps: Option<Vec<String>>,
    min_size: Option<usize>,
    max_size: usize,
    content_hash: Option<i64>,
    mime_types: Option<Vec<String>>,
    selected_mime: Option<String>,
  ) -> Result<i64, StashError> {
    let path = self.db_path.clone();
    blocking::unblock(move || {
      let db = Self::open_db_internal(&path)?;
      db.store_entry(
        std::io::Cursor::new(data),
        max_dedupe_search,
        max_items,
        excluded_apps.as_deref(),
        min_size,
        max_size,
        content_hash,
        mime_types.as_deref(),
        selected_mime.as_deref(),
      )
    })
    .await
  }

  pub async fn set_expiration(
    &self,
    id: i64,
    expires_at: f64,
  ) -> Result<(), StashError> {
    let path = self.db_path.clone();
    blocking::unblock(move || {
      let db = Self::open_db_internal(&path)?;
      db.set_expiration(id, expires_at)
    })
    .await
  }

  pub async fn load_all_expirations(
    &self,
  ) -> Result<Vec<(f64, i64)>, StashError> {
    let path = self.db_path.clone();
    blocking::unblock(move || {
      let db = Self::open_db_internal(&path)?;
      let mut stmt = db
        .conn
        .prepare(
          "SELECT expires_at, id FROM clipboard WHERE expires_at IS NOT NULL \
           AND (is_expired IS NULL OR is_expired = 0) ORDER BY expires_at ASC",
        )
        .map_err(|e| StashError::ListDecode(e.to_string().into()))?;
      stmt
        .query_map([], |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| StashError::ListDecode(e.to_string().into()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| StashError::ListDecode(e.to_string().into()))
    })
    .await
  }

  /// See [`SqliteClipboardDb::expiry_state`].
  pub async fn get_expiry_state(
    &self,
    id: i64,
  ) -> Result<ExpiryState, StashError> {
    let path = self.db_path.clone();
    blocking::unblock(move || {
      let db = Self::open_db_internal(&path)?;
      db.expiry_state(id)
    })
    .await
  }

  pub async fn mark_expired(&self, id: i64) -> Result<(), StashError> {
    let path = self.db_path.clone();
    blocking::unblock(move || {
      let db = Self::open_db_internal(&path)?;
      db.conn
        .execute("UPDATE clipboard SET is_expired = 1 WHERE id = ?1", [id])
        .map_err(|e| StashError::Store(e.to_string().into()))?;
      Ok(())
    })
    .await
  }

  fn open_db_internal(path: &PathBuf) -> Result<SqliteClipboardDb, StashError> {
    let conn = rusqlite::Connection::open(path).map_err(|e| {
      StashError::Store(format!("failed to open database: {e}").into())
    })?;
    SqliteClipboardDb::new(conn, path.clone())
  }
}

#[cfg(test)]
mod tests {
  use std::{collections::HashSet, hash::Hasher};

  use tempfile::tempdir;

  use super::*;
  use crate::hash::Fnv1aHasher;

  fn setup_test_db() -> (AsyncClipboardDb, tempfile::TempDir) {
    let temp_dir = tempdir().expect("Failed to create temp dir");
    let db_path = temp_dir.path().join("test.db");

    // Create initial database
    {
      let conn =
        rusqlite::Connection::open(&db_path).expect("Failed to open database");
      crate::db::SqliteClipboardDb::new(conn, db_path.clone())
        .expect("Failed to create database");
    }

    let async_db = AsyncClipboardDb::new(db_path);
    (async_db, temp_dir)
  }

  #[test]
  fn test_async_store_entry() {
    smol::block_on(async {
      let (async_db, _temp_dir) = setup_test_db();
      let data = b"async test data";

      let id = async_db
        .store_entry(
          data.to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("Failed to store entry");

      assert!(id > 0, "Should return positive id");

      // Verify it was stored by checking content hash
      let hash = async_db
        .get_expiry_state(id)
        .await
        .expect("Failed to get hash")
        .expect("Entry should exist")
        .0
        .expect("Hash should exist");

      // Calculate expected hash
      let mut hasher = Fnv1aHasher::new();
      hasher.write(data);
      let expected_hash = hasher.finish();

      assert_eq!(hash, expected_hash, "Stored hash should match");
    });
  }

  #[test]
  fn test_async_set_expiration_and_load() {
    smol::block_on(async {
      let (async_db, _temp_dir) = setup_test_db();
      let data = b"expiring entry";

      let id = async_db
        .store_entry(
          data.to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("Failed to store entry");

      let expires_at = 1234567890.5;
      async_db
        .set_expiration(id, expires_at)
        .await
        .expect("Failed to set expiration");

      // Load all expirations
      let expirations = async_db
        .load_all_expirations()
        .await
        .expect("Failed to load expirations");

      assert_eq!(expirations.len(), 1, "Should have one expiration");
      assert!(
        (expirations[0].0 - expires_at).abs() < 0.001,
        "Expiration time should match"
      );
      assert_eq!(expirations[0].1, id, "Expiration id should match");
    });
  }

  #[test]
  fn test_async_mark_expired() {
    smol::block_on(async {
      let (async_db, _temp_dir) = setup_test_db();
      let data = b"entry to expire";

      let id = async_db
        .store_entry(
          data.to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("Failed to store entry");

      async_db
        .mark_expired(id)
        .await
        .expect("Failed to mark as expired");

      // Load expirations, this should be empty since entry is now marked
      // expired
      let expirations = async_db
        .load_all_expirations()
        .await
        .expect("Failed to load expirations");

      assert!(
        expirations.is_empty(),
        "Expired entries should not be loaded"
      );
    });
  }

  #[test]
  fn test_async_get_expiry_state() {
    smol::block_on(async {
      let (async_db, _temp_dir) = setup_test_db();

      assert_eq!(async_db.get_expiry_state(999999).await.expect("read"), None);

      let id = async_db
        .store_entry(
          b"entry with expiry".to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("store");
      async_db
        .set_expiration(id, 1234.5)
        .await
        .expect("set expiration");

      let (hash, expires_at) = async_db
        .get_expiry_state(id)
        .await
        .expect("read")
        .expect("entry exists");
      assert!(hash.is_some());
      assert_eq!(expires_at, Some(1234.5));
    });
  }

  #[test]
  fn test_async_clone() {
    let (async_db, _temp_dir) = setup_test_db();
    let cloned = async_db.clone();

    smol::block_on(async {
      // Both handles write to the same database. Use distinct content so the
      // stores are genuinely separate entries (identical content would be
      // collapsed into one by the move-to-top dedup).
      let id1 = async_db
        .store_entry(
          b"clone test one".to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("Failed with original");

      let id2 = cloned
        .store_entry(
          b"clone test two".to_vec(),
          100,
          1000,
          None,
          None,
          5_000_000,
          None,
          None,
          None,
        )
        .await
        .expect("Failed with clone");

      assert_ne!(id1, id2, "Should store as separate entries");

      // Both entries must be visible through the shared database: the entry
      // written via the original handle is readable through the clone, and
      // vice versa.
      assert!(
        cloned
          .get_expiry_state(id1)
          .await
          .expect("Failed to read id1")
          .is_some(),
        "Clone should see entry written by original"
      );
      assert!(
        async_db
          .get_expiry_state(id2)
          .await
          .expect("Failed to read id2")
          .is_some(),
        "Original should see entry written by clone"
      );
    });
  }

  #[test]
  fn test_async_concurrent_operations() {
    smol::block_on(async {
      let (async_db, _temp_dir) = setup_test_db();

      // Spawn multiple concurrent store operations
      let futures: Vec<_> = (0..5)
        .map(|i| {
          let db = async_db.clone();
          let data = format!("concurrent test {}", i).into_bytes();
          smol::spawn(async move {
            db.store_entry(
              data, 100, 1000, None, None, 5_000_000, None, None, None,
            )
            .await
          })
        })
        .collect();

      let results: Result<Vec<_>, _> = futures::future::join_all(futures)
        .await
        .into_iter()
        .collect();

      let ids = results.expect("All stores should succeed");
      assert_eq!(ids.len(), 5, "Should have 5 entries");

      // All IDs should be unique
      let unique_ids: HashSet<_> = ids.iter().collect();
      assert_eq!(unique_ids.len(), 5, "All IDs should be unique");
    });
  }
}
