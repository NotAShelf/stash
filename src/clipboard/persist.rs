use wl_clipboard_rs::copy::{
  ClipboardType,
  MimeSource,
  MimeType as CopyMimeType,
  Options,
  ServeRequests,
  Source,
};

/// Cap paste requests per serving thread so stale offers cannot linger.
const MAX_SERVE_REQUESTS: usize = 1000;

/// Result type for persistence operations.
pub type PersistenceResult<T> = Result<T, PersistenceError>;

/// Errors that can occur during clipboard persistence.
#[derive(Debug, thiserror::Error)]
pub enum PersistenceError {
  #[error("failed to prepare copy: {0}")]
  PrepareFailed(String),

  #[error("clipboard data too large: {0} bytes")]
  DataTooLarge(usize),

  #[error("clipboard content is empty")]
  EmptyContent,

  #[error("no selected mime type to offer")]
  NoSelectedMime,
}

/// Clipboard data captured from one selection, for persistence.
#[derive(Debug, Clone)]
pub struct ClipboardData {
  /// The actual clipboard content.
  pub content: Vec<u8>,

  /// Selected MIME type. Other offered types were never read and must not
  /// be advertised for these bytes (except plain-text aliases).
  pub selected_mime: String,
}

impl ClipboardData {
  /// Create new clipboard data.
  pub fn new(content: Vec<u8>, selected_mime: String) -> Self {
    Self {
      content,
      selected_mime,
    }
  }

  /// Check if data is valid for persistence.
  pub fn is_valid(&self) -> Result<(), PersistenceError> {
    const MAX_SIZE: usize = 100 * 1024 * 1024; // 100MB

    if self.content.is_empty() {
      return Err(PersistenceError::EmptyContent);
    }

    if self.content.len() > MAX_SIZE {
      return Err(PersistenceError::DataTooLarge(self.content.len()));
    }

    if self.selected_mime.is_empty()
      || crate::mime::is_non_content_mime(&self.selected_mime)
    {
      return Err(PersistenceError::NoSelectedMime);
    }

    Ok(())
  }
}

/// Serve captured bytes from a background thread via `wl-clipboard-rs`.
/// Non-foreground copies run until selection takeover or MAX_SERVE_REQUESTS,
/// avoiding forked children that inherited `blocking-*` names and parent FDs.
pub fn persist_clipboard(data: ClipboardData) -> PersistenceResult<()> {
  // Validate data
  data.is_valid()?;

  let mut opts = Options::new();
  opts.clipboard(ClipboardType::Regular);
  opts.serve_requests(ServeRequests::Only(MAX_SERVE_REQUESTS));
  let (copy_mime, omit_additional) = copy_mime_type(&data.selected_mime);
  if omit_additional {
    opts.omit_additional_text_mime_types(true);
  }
  // Offer a private marker so the watcher skips its own selections instead
  // of re-ingesting them (which could corrupt non-ASCII text via STRING or
  // ping-pong concurrent copies). Keep the content bytes as the marker
  // payload so pickers that fall back to the first offered type still read
  // valid bytes, and list content first for plain-text alias expansion.
  opts
    .copy_multi(vec![
      MimeSource {
        source:    Source::Bytes(data.content.clone().into()),
        mime_type: copy_mime,
      },
      MimeSource {
        source:    Source::Bytes(data.content.into()),
        mime_type: CopyMimeType::Specific(
          crate::mime::STASH_PERSIST_MARKER_BASE.to_string(),
        ),
      },
    ])
    .map_err(|e| PersistenceError::PrepareFailed(e.to_string()))
}

// Use CopyMimeType::Text for plain text so XWayland and minimal clients get
// standard aliases. Other textual types omit them to avoid serving non-plain
// bytes (such as HTML) as text/plain.
fn copy_mime_type(selected: &str) -> (CopyMimeType, bool) {
  if crate::mime::mime_base(selected) == "text/plain" {
    (CopyMimeType::Text, false)
  } else {
    (
      CopyMimeType::Specific(selected.to_string()),
      wl_clipboard_rs::utils::is_text(selected),
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_clipboard_data_validation() {
    // Valid data
    let valid = ClipboardData::new(b"hello".to_vec(), "text/plain".to_string());
    assert!(valid.is_valid().is_ok());

    // Empty content
    let empty = ClipboardData::new(vec![], "text/plain".to_string());
    assert!(matches!(
      empty.is_valid(),
      Err(PersistenceError::EmptyContent)
    ));

    // No selected MIME type (or a non-content control target)
    let no_mime = ClipboardData::new(b"hello".to_vec(), String::new());
    assert!(matches!(
      no_mime.is_valid(),
      Err(PersistenceError::NoSelectedMime)
    ));
    let control = ClipboardData::new(b"hello".to_vec(), "TARGETS".to_string());
    assert!(matches!(
      control.is_valid(),
      Err(PersistenceError::NoSelectedMime)
    ));

    // Too large
    let huge = ClipboardData::new(
      vec![0u8; 101 * 1024 * 1024], // 101MB
      "text/plain".to_string(),
    );
    assert!(matches!(
      huge.is_valid(),
      Err(PersistenceError::DataTooLarge(_))
    ));
  }

  #[test]
  fn test_clipboard_data_creation() {
    let data =
      ClipboardData::new(b"test content".to_vec(), "text/plain".to_string());

    assert_eq!(data.content, b"test content");
    assert_eq!(data.selected_mime, "text/plain");
  }

  #[test]
  fn test_copy_mime_type_mapping() {
    assert_eq!(
      copy_mime_type("text/plain;charset=utf-8"),
      (CopyMimeType::Text, false)
    );
    assert_eq!(copy_mime_type("Text/Plain"), (CopyMimeType::Text, false));
    assert_eq!(
      copy_mime_type("text/html"),
      (CopyMimeType::Specific("text/html".to_string()), true)
    );
    assert_eq!(
      copy_mime_type("text/uri-list"),
      (CopyMimeType::Specific("text/uri-list".to_string()), true)
    );
    assert_eq!(
      copy_mime_type("image/png"),
      (CopyMimeType::Specific("image/png".to_string()), false)
    );
  }

  #[test]
  fn test_persist_marker_mime() {
    let marker = crate::mime::STASH_PERSIST_MARKER_BASE;
    assert!(crate::mime::is_stash_persist_marker(marker));
    assert!(crate::mime::is_non_content_mime(marker));
  }
}
