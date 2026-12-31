use imagesize::ImageType;

/// Detect MIME type of clipboard data. We try binary detection first using
/// [`imagesize`] followed by a check for text/uri-list for file manager copies
/// and finally fall back to text/plain for UTF-8 or [`None`] for binary.
pub fn detect_mime(data: &[u8]) -> Option<String> {
  if data.is_empty() {
    return None;
  }

  // Try image detection first
  if let Ok(img_type) = imagesize::image_type(data) {
    return Some(image_type_to_mime(img_type));
  }

  // Check if it's UTF-8 text.
  //
  // Reject content with embedded NUL bytes: real plain text never contains
  // them, and their presence is a strong signal of UTF-16 (e.g. Firefox's
  // text/html and text/_moz_* representations, where ASCII-range characters
  // are `XX 00`). Such data trivially passes `from_utf8`, but labeling it
  // text/plain truncates it at the first NUL on paste. Fall through to binary
  // detection instead.
  if let Ok(text) = std::str::from_utf8(data)
    && !text.contains('\0')
  {
    let trimmed = text.trim();

    // Check for text/uri-list format (file paths from file managers)
    if is_uri_list(trimmed) {
      return Some("text/uri-list".to_string());
    }

    // Default to plain text
    return Some("text/plain".to_string());
  }

  // Unknown binary data
  None
}

fn is_x11_text_atom(mime: &str) -> bool {
  matches!(mime, "UTF8_STRING" | "STRING" | "TEXT")
}

/// Lowercased media type without parameters (X11 atoms stay exact elsewhere).
pub fn mime_base(mime: &str) -> String {
  mime
    .split(';')
    .next()
    .unwrap_or(mime)
    .trim()
    .to_ascii_lowercase()
}

/// ICCCM protocol targets that carry no clipboard payload.
pub fn is_control_target(mime: &str) -> bool {
  matches!(mime, "TARGETS" | "TIMESTAMP" | "SAVE_TARGETS" | "MULTIPLE")
}

/// Marker MIME type added to `stash watch --persist` offers.
pub const STASH_PERSIST_MARKER_BASE: &str = "application/x-stash-persist";

/// Whether `mime` is the persist marker (ignoring parameters).
pub fn is_stash_persist_marker(mime: &str) -> bool {
  mime_base(mime) == STASH_PERSIST_MARKER_BASE
}

/// Controls, password hint, Chromium tokens, and the persist marker.
pub fn is_non_content_mime(mime: &str) -> bool {
  is_control_target(mime)
    || mime.eq_ignore_ascii_case(
      wl_clipboard_rs::utils::PASSWORD_MANAGER_HINT_MIME_TYPE,
    )
    || mime_base(mime).starts_with("chromium/x-internal-")
    || is_stash_persist_marker(mime)
}

/// Mozilla internal flavors (`text/_moz_*`, `text/x-moz-url*`).
pub fn is_mozilla_auxiliary_mime(mime: &str) -> bool {
  let base = mime_base(mime);
  base.starts_with("text/_moz_") || base.starts_with("text/x-moz-url")
}

/// Whether `mime` is `text/html` (ignoring parameters).
pub fn is_html_mime(mime: &str) -> bool {
  mime_base(mime) == "text/html"
}

fn is_plain_text_mime(mime: &str) -> bool {
  mime_base(mime) == "text/plain"
}

// Lossless UTF-8 plain-text targets.
fn is_utf8_text_rep(mime: &str) -> bool {
  mime == "UTF8_STRING" || is_plain_text_mime(mime)
}

// Legacy X11 atoms whose bytes may not be UTF-8 (STRING decodes as Latin-1,
// so UTF-8 bytes served under it mojibake). Prefer UTF-8 targets when offered.
fn is_legacy_text_atom(mime: &str) -> bool {
  matches!(mime, "STRING" | "TEXT" | "COMPOUND_TEXT")
}

/// Pick the primary target from an ordered offer, skipping non-content and
/// Mozilla auxiliary types unless nothing else remains. Under `any`, images
/// beat text, legacy X11 atoms yield to UTF-8 text, and plain text beats
/// other non-HTML types after a leading HTML or Mozilla wrapper.
pub fn select_primary_mime<'a>(
  offered: &'a [String],
  preference: &str,
) -> Option<&'a String> {
  let candidates: Vec<&'a String> = offered
    .iter()
    .filter(|mime| {
      !is_non_content_mime(mime) && !is_mozilla_auxiliary_mime(mime)
    })
    .collect();

  let has_utf8_rep = candidates.iter().any(|mime| is_utf8_text_rep(mime));

  if preference == "text" {
    // Drop legacy atoms when UTF-8 text exists so is_text won't pick STRING.
    let lib_input: Vec<String> = candidates
      .iter()
      .filter(|mime| !(has_utf8_rep && is_legacy_text_atom(mime)))
      .map(|mime| (*mime).clone())
      .collect();
    let selected = wl_clipboard_rs::paste::select_mime_type(
      lib_input,
      wl_clipboard_rs::paste::MimeType::Text,
    );
    if let Some(selected) = selected {
      return candidates.iter().find(|mime| ***mime == selected).copied();
    }
    // Fall back to any remaining text offer (for example, case variants).
    return offered.iter().find(|mime| {
      !is_non_content_mime(mime)
        && (is_mozilla_auxiliary_mime(mime)
          || is_x11_text_atom(mime)
          || mime_base(mime).starts_with("text/"))
    });
  }

  let first = candidates
    .iter()
    .find(|mime| !(has_utf8_rep && is_legacy_text_atom(mime)))
    .copied()
    .or_else(|| candidates.first().copied())
    .or_else(|| offered.iter().find(|mime| !is_non_content_mime(mime)))?;
  let image = candidates
    .iter()
    .find(|mime| mime_base(mime).starts_with("image/"))
    .copied();

  if preference == "image" {
    return image.or(Some(first));
  }

  if let Some(image) = image {
    return Some(image);
  }

  // Treat a leading Mozilla auxiliary offer as an HTML wrapper too.
  let leading_wrapper = offered
    .iter()
    .find(|mime| !is_non_content_mime(mime))
    .is_some_and(|mime| is_html_mime(mime) || is_mozilla_auxiliary_mime(mime));
  if leading_wrapper {
    return candidates
      .iter()
      .find(|mime| is_plain_text_mime(mime))
      .copied()
      .or_else(|| {
        candidates
          .iter()
          .find(|mime| {
            !(is_html_mime(mime) || has_utf8_rep && is_legacy_text_atom(mime))
          })
          .copied()
      })
      .or(Some(first));
  }

  Some(first)
}

fn decode_utf16_strict(data: &[u8], big_endian: bool) -> Option<Vec<u8>> {
  // Reject a BOM that contradicts the expected byte order
  match data {
    [0xFF, 0xFE, ..] if big_endian => return None,
    [0xFE, 0xFF, ..] if !big_endian => return None,
    _ => {},
  }
  let body = match (big_endian, data) {
    (false, [0xFF, 0xFE, rest @ ..]) => rest,
    (true, [0xFE, 0xFF, rest @ ..]) => rest,
    _ => data,
  };
  if body.len() % 2 == 1 {
    return None;
  }
  let units: Vec<u16> = body
    .as_chunks::<2>()
    .0
    .iter()
    .map(|pair| {
      if big_endian {
        u16::from_be_bytes([pair[0], pair[1]])
      } else {
        u16::from_le_bytes([pair[0], pair[1]])
      }
    })
    .collect();
  // Reject U+FFFE/U+FFFF noncharacters (wrong byte order or binary data).
  if units.iter().any(|&u| u == 0xFFFE || u == 0xFFFF) {
    return None;
  }
  String::from_utf16(&units).ok().map(|s| s.into_bytes())
}

// Guess BOM-less UTF-16 endianness from NUL counts.
// Needs at least 4 code units and a strict 3/4 majority in one lane.
fn sniff_utf16_endian(data: &[u8]) -> Option<bool> {
  if data.len() < 8 || data.len() % 2 == 1 {
    return None;
  }
  let (mut le, mut be, mut total) = (0usize, 0usize, 0usize);
  for pair in data.as_chunks::<2>().0 {
    total += 1;
    if pair[1] == 0 {
      le += 1;
    }
    if pair[0] == 0 {
      be += 1;
    }
  }
  if le >= 4 && le * 4 >= total * 3 && le > be {
    Some(false)
  } else if be >= 4 && be * 4 >= total * 3 && be > le {
    Some(true)
  } else {
    None
  }
}

fn contains_disallowed_controls(data: &[u8]) -> bool {
  std::str::from_utf8(data).map_or(true, |text| {
    text.chars().any(|c| {
      matches!(
        c,
        '\u{0}'..='\u{8}'
          | '\u{e}'..='\u{1f}'
          | '\u{7f}'..='\u{9f}'
          | '\u{fffe}'
          | '\u{ffff}'
      )
    })
  })
}

// Strictly transcode UTF-16 to UTF-8 from a BOM or NUL-pattern sniff.
fn transcode_utf16(data: &[u8]) -> Option<Vec<u8>> {
  match data {
    [0xFF, 0xFE, ..] => decode_utf16_strict(data, false),
    [0xFE, 0xFF, ..] => decode_utf16_strict(data, true),
    _ => {
      let big_endian = sniff_utf16_endian(data)?;
      let transcoded = decode_utf16_strict(data, big_endian)?;
      // Only sniffed payloads need this filter to skip NUL-padded binary data.
      (!contains_disallowed_controls(&transcoded)).then_some(transcoded)
    },
  }
}

// Lowercased `charset` value (simple `;` split, no quote parsing).
fn declared_charset(mime: &str) -> Option<String> {
  for param in mime.split(';').skip(1) {
    let Some((key, value)) = param.split_once('=') else {
      continue;
    };
    if !key.trim().eq_ignore_ascii_case("charset") {
      continue;
    }
    let value = value.trim().trim_matches('"').trim();
    return Some(value.to_ascii_lowercase());
  }
  None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclaredCharset {
  Utf16Le,
  Utf16Be,
  // Generic utf-16/ucs-2 is often LE on clipboards, so use BOM/sniff.
  GenericUtf16,
  // UTF-16 BOMs cannot appear in UTF-8/ASCII (Firefox emits them on X11).
  AsciiNonUtf16,
  // Other declared charsets (e.g. Latin-1) are never decoded as UTF-16.
  NonUtf16,
}

fn declared_utf16(mime: &str) -> Option<DeclaredCharset> {
  match declared_charset(mime)?.as_str() {
    "utf-16le" | "utf-16-le" | "ucs-2le" | "ucs-2-le" => {
      Some(DeclaredCharset::Utf16Le)
    },
    "utf-16be" | "utf-16-be" | "ucs-2be" | "ucs-2-be" => {
      Some(DeclaredCharset::Utf16Be)
    },
    "utf-16" | "ucs-2" => Some(DeclaredCharset::GenericUtf16),
    "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968" => {
      Some(DeclaredCharset::AsciiNonUtf16)
    },
    _ => Some(DeclaredCharset::NonUtf16),
  }
}

/// Whether `mime` is textual (empty counts as textual for UTF-16 sniffing).
pub fn is_textual_mime(mime: &str) -> bool {
  let base = mime_base(mime);
  base.is_empty()
    || base.starts_with("text/")
    || is_x11_text_atom(mime)
    || base == "application/json"
}

fn latin1_to_utf8(data: &[u8]) -> Vec<u8> {
  data
    .iter()
    .map(|&b| char::from(b))
    .collect::<String>()
    .into_bytes()
}

// Rewrite or append `charset=utf-8` so transcoded bytes aren't re-decoded.
fn with_utf8_charset(mime: &str) -> String {
  let mut found = false;
  let mut parts: Vec<&str> = mime.split(';').collect();
  for part in parts.iter_mut().skip(1) {
    if let Some((key, _)) = part.split_once('=')
      && key.trim().eq_ignore_ascii_case("charset")
    {
      *part = "charset=utf-8";
      found = true;
    }
  }
  let joined = parts.join(";");
  if found || joined.is_empty() || is_x11_text_atom(mime) {
    joined
  } else {
    format!("{};charset=utf-8", joined.trim_end_matches(';'))
  }
}

// Transcode textual UTF-16 payloads to UTF-8 and relabel charset.
fn normalize_utf16_text(mime: &str, data: &[u8]) -> Option<(String, Vec<u8>)> {
  if !is_textual_mime(mime) {
    return None;
  }
  let transcoded = match declared_utf16(mime) {
    Some(DeclaredCharset::Utf16Le) => decode_utf16_strict(data, false)?,
    Some(DeclaredCharset::Utf16Be) => decode_utf16_strict(data, true)?,
    Some(DeclaredCharset::GenericUtf16) => transcode_utf16(data)?,
    Some(DeclaredCharset::AsciiNonUtf16) => {
      match data {
        [0xFF, 0xFE, ..] => decode_utf16_strict(data, false)?,
        [0xFE, 0xFF, ..] => decode_utf16_strict(data, true)?,
        _ => return None,
      }
    },
    Some(DeclaredCharset::NonUtf16) => return None,
    None => transcode_utf16(data)?,
  };
  if transcoded.is_empty() || transcoded.contains(&0) {
    return None;
  }
  Some((with_utf8_charset(mime), transcoded))
}

/// Normalize UTF-16, declared Latin-1, and X11 text atoms to UTF-8.
pub fn normalize_text_payload(mime: &str, data: &[u8]) -> (String, Vec<u8>) {
  if mime.trim().is_empty() {
    let (detected, bytes) = normalize_unlabeled_payload(data);
    return (detected.unwrap_or_default(), bytes);
  }
  if let Some((mime, transcoded)) = normalize_utf16_text(mime, data) {
    if is_x11_text_atom(&mime) {
      // Already UTF-8, so skip the atom's Latin-1 conversion below.
      return ("text/plain;charset=utf-8".to_string(), transcoded);
    }
    return (mime, transcoded);
  }
  if is_textual_mime(mime)
    && !data.contains(&0)
    && matches!(
      declared_charset(mime).as_deref(),
      Some("iso-8859-1" | "iso8859-1" | "latin1" | "latin-1")
    )
  {
    return (with_utf8_charset(mime), latin1_to_utf8(data));
  }
  normalize_x11_text(mime, data)
    .unwrap_or_else(|| (mime.to_string(), data.to_vec()))
}

/// Detect MIME first so known binary data is never sniffed as UTF-16.
pub fn normalize_unlabeled_payload(data: &[u8]) -> (Option<String>, Vec<u8>) {
  let detected = detect_mime(data);
  if detected
    .as_deref()
    .is_some_and(|mime| !is_textual_mime(mime))
  {
    return (detected, data.to_vec());
  }
  if let Some((_, transcoded)) = normalize_utf16_text("", data) {
    return (detect_mime(&transcoded), transcoded);
  }
  (detected, data.to_vec())
}

// Convert valid X11 text atoms to `text/plain;charset=utf-8`.
fn normalize_x11_text(mime: &str, data: &[u8]) -> Option<(String, Vec<u8>)> {
  let plain = || "text/plain;charset=utf-8".to_string();
  match mime {
    "UTF8_STRING" => {
      let text = std::str::from_utf8(data).ok()?;
      (!text.contains('\0')).then(|| (plain(), data.to_vec()))
    },
    "STRING" => {
      // Reject controls and C1 bytes (0x80..=0x9F, often CP1252 punctuation).
      let has_disallowed = data.iter().any(|&b| {
        b == 0
          || b == 0x7F
          || (0x80..=0x9F).contains(&b)
          || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0B | 0x0C))
      });
      (!has_disallowed).then(|| (plain(), latin1_to_utf8(data)))
    },
    "TEXT" => {
      if data.contains(&0) || data.contains(&0x1B) {
        return None;
      }
      // Without ISO-2022 escapes, accept UTF-8 or C1-free Latin-1.
      match std::str::from_utf8(data) {
        Ok(text) if !text.contains('\0') => Some((plain(), data.to_vec())),
        _ if data.iter().any(|&b| (0x80..=0x9F).contains(&b)) => None,
        _ => Some((plain(), latin1_to_utf8(data))),
      }
    },
    _ => None,
  }
}

/// Convert [`imagesize`] [`ImageType`] to MIME type string
fn image_type_to_mime(img_type: ImageType) -> String {
  let mime = match img_type {
    ImageType::Png => "image/png",
    ImageType::Jpeg => "image/jpeg",
    ImageType::Gif => "image/gif",
    ImageType::Bmp => "image/bmp",
    ImageType::Tiff => "image/tiff",
    ImageType::Webp => "image/webp",
    ImageType::Aseprite => "image/x-aseprite",
    ImageType::Dds(_) => "image/vnd.ms-dds",
    ImageType::Exr => "image/aces",
    ImageType::Farbfeld => "image/farbfeld",
    ImageType::Hdr => "image/vnd.radiance",
    ImageType::Ico => "image/x-icon",
    ImageType::Ilbm => "image/ilbm",
    ImageType::Jxl => "image/jxl",
    ImageType::Ktx2 => "image/ktx2",
    ImageType::Pnm => "image/x-portable-anymap",
    ImageType::Psd => "image/vnd.adobe.photoshop",
    ImageType::Qoi => "image/qoi",
    ImageType::Tga => "image/x-tga",
    ImageType::Vtf => "image/x-vtf",
    ImageType::Heif(imagesize::Compression::Hevc) => "image/heic",
    ImageType::Heif(_) => "image/heif",
    _ => "application/octet-stream",
  };
  mime.to_string()
}

/// Check if text is a URI list per RFC 2483.
///
/// Used when copying files from file managers - they provide file paths
/// as text/uri-list format (`file://` URIs, one per line, `#` for comments).
fn is_uri_list(text: &str) -> bool {
  if text.is_empty() {
    return false;
  }

  // Must start with a URI scheme to even consider it
  if !text.starts_with("file://")
    && !text.starts_with("http://")
    && !text.starts_with("https://")
    && !text.starts_with("ftp://")
    && !text.starts_with('#')
  {
    return false;
  }

  let lines: Vec<&str> = text.lines().map(str::trim).collect();

  // Check first non-comment line is a URI
  let first_content =
    lines.iter().find(|l| !l.is_empty() && !l.starts_with('#'));

  if let Some(line) = first_content {
    line.starts_with("file://")
      || line.starts_with("http://")
      || line.starts_with("https://")
      || line.starts_with("ftp://")
  } else {
    false
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_empty_data() {
    assert_eq!(detect_mime(b""), None);
  }

  #[test]
  fn test_plain_text() {
    let data = b"Hello, world!";
    assert_eq!(detect_mime(data), Some("text/plain".to_string()));
  }

  #[test]
  fn test_uri_list_single_file() {
    let data = b"file:///home/user/document.pdf";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_uri_list_multiple_files() {
    let data = b"file:///home/user/file1.txt\nfile:///home/user/file2.txt";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_uri_list_with_comments() {
    let data = b"# Comment\nfile:///home/user/file.txt";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_uri_list_http() {
    let data = b"https://example.com/image.png";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_not_uri_list() {
    let data = b"This is just text with file:// in the middle";
    assert_eq!(detect_mime(data), Some("text/plain".to_string()));
  }

  #[test]
  fn test_utf16le_not_plain_text() {
    // UTF-16LE "<html". This passes from_utf8 (all bytes < 0x80) but contains
    // NUL bytes. Must not be labeled text/plain, or it truncates at `<` on
    // paste.
    let data = b"<\x00h\x00t\x00m\x00l\x00";
    assert_ne!(detect_mime(data), Some("text/plain".to_string()));
  }

  #[test]
  fn test_unknown_binary() {
    // Binary data that's not UTF-8 and not a known format
    let data = b"\x80\x81\x82\x83\x84\x85\x86\x87";
    assert_eq!(detect_mime(data), None);
  }

  #[test]
  fn test_uri_list_trailing_newline() {
    let data = b"file:///foo\n";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_uri_list_ftp() {
    let data = b"ftp://host/path";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_uri_list_mixed_schemes() {
    let data = b"file:///home/user/doc.pdf\nhttps://example.com/file.zip";
    assert_eq!(detect_mime(data), Some("text/uri-list".to_string()));
  }

  #[test]
  fn test_plain_url_in_text() {
    let data = b"visit http://example.com for info";
    assert_eq!(detect_mime(data), Some("text/plain".to_string()));
  }

  #[test]
  fn test_png_magic_bytes() {
    // Real PNG header: 8-byte signature + minimal IHDR chunk
    let data: &[u8] = &[
      0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
      0x00, 0x00, 0x00, 0x0D, // IHDR chunk length
      0x49, 0x48, 0x44, 0x52, // "IHDR"
      0x00, 0x00, 0x00, 0x01, // width: 1
      0x00, 0x00, 0x00, 0x01, // height: 1
      0x08, 0x02, // bit depth: 8, color type: 2 (RGB)
      0x00, 0x00, 0x00, // compression, filter, interlace
      0x90, 0x77, 0x53, 0xDE, // CRC
    ];
    assert_eq!(detect_mime(data), Some("image/png".to_string()));
  }

  #[test]
  fn test_jpeg_magic_bytes() {
    // JPEG SOI marker + APP0 (JFIF) marker
    let data: &[u8] = &[
      0xFF, 0xD8, 0xFF, 0xE0, // SOI + APP0
      0x00, 0x10, // Length
      0x4A, 0x46, 0x49, 0x46, 0x00, // "JFIF\0"
      0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00,
    ];
    assert_eq!(detect_mime(data), Some("image/jpeg".to_string()));
  }

  #[test]
  fn test_gif_magic_bytes() {
    // GIF89a header
    let data: &[u8] = &[
      0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // "GIF89a"
      0x01, 0x00, 0x01, 0x00, // 1x1
      0x80, 0x00, 0x00, // GCT flag, bg, aspect
    ];
    assert_eq!(detect_mime(data), Some("image/gif".to_string()));
  }

  #[test]
  fn test_webp_magic_bytes() {
    // RIFF....WEBP header
    let data: &[u8] = &[
      0x52, 0x49, 0x46, 0x46, // "RIFF"
      0x24, 0x00, 0x00, 0x00, // file size
      0x57, 0x45, 0x42, 0x50, // "WEBP"
      0x56, 0x50, 0x38, 0x20, // "VP8 "
      0x18, 0x00, 0x00, 0x00, // chunk size
      0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, // VP8 bitstream
      0x01, 0x00, 0x01, 0x00, // width/height
    ];
    assert_eq!(detect_mime(data), Some("image/webp".to_string()));
  }

  #[test]
  fn test_whitespace_only() {
    let data = b"   \n\t  ";
    // Valid UTF-8 text, even if only whitespace. [`detect_mime`] doesn't reject
    // it (store_entry rejects it separately). As text it's text/plain.
    assert_eq!(detect_mime(data), Some("text/plain".to_string()));
  }

  #[test]
  fn test_normalize_x11_text() {
    assert_eq!(
      normalize_x11_text("UTF8_STRING", "héllo".as_bytes()),
      Some((
        "text/plain;charset=utf-8".into(),
        "héllo".as_bytes().to_vec()
      ))
    );
    assert_eq!(
      normalize_x11_text("STRING", b"caf\xe9"),
      Some((
        "text/plain;charset=utf-8".into(),
        "café".as_bytes().to_vec()
      ))
    );
    assert_eq!(
      normalize_x11_text("TEXT", b"plain"),
      Some(("text/plain;charset=utf-8".into(), b"plain".to_vec()))
    );
    assert_eq!(normalize_x11_text("UTF8_STRING", b"\xff"), None);
    // Reject NULs so untranscoded UTF-16 isn't relabeled.
    assert_eq!(normalize_x11_text("STRING", b"a\0b"), None);
    // Reject ASCII controls (outside tab/newline/CR/VT/FF) and C1 bytes.
    assert_eq!(normalize_x11_text("STRING", b"a\x1bb"), None);
    assert_eq!(normalize_x11_text("STRING", b"a\x93b"), None);
    assert_eq!(normalize_x11_text("TEXT", b"a\x93b"), None);
    assert_eq!(
      normalize_x11_text("STRING", b"caf\xe9\t\r\n"),
      Some((
        "text/plain;charset=utf-8".into(),
        "café\t\r\n".as_bytes().to_vec()
      ))
    );
    assert_eq!(normalize_x11_text("TEXT", b"a\0b"), None);
    assert_eq!(normalize_x11_text("text/plain", b"x"), None);
    assert!(is_x11_text_atom("UTF8_STRING"));
    assert!(!is_x11_text_atom("COMPOUND_TEXT"));
  }

  #[test]
  fn test_image_type_to_mime_coverage() {
    assert_eq!(image_type_to_mime(ImageType::Png), "image/png");
    assert_eq!(image_type_to_mime(ImageType::Jpeg), "image/jpeg");
    assert_eq!(image_type_to_mime(ImageType::Gif), "image/gif");
    assert_eq!(image_type_to_mime(ImageType::Bmp), "image/bmp");
    assert_eq!(image_type_to_mime(ImageType::Tiff), "image/tiff");
    assert_eq!(image_type_to_mime(ImageType::Webp), "image/webp");
    assert_eq!(image_type_to_mime(ImageType::Aseprite), "image/x-aseprite");
    assert_eq!(
      image_type_to_mime(ImageType::Dds(imagesize::DdsCompression::Bc1)),
      "image/vnd.ms-dds"
    );
    assert_eq!(image_type_to_mime(ImageType::Exr), "image/aces");
    assert_eq!(image_type_to_mime(ImageType::Farbfeld), "image/farbfeld");
    assert_eq!(image_type_to_mime(ImageType::Hdr), "image/vnd.radiance");
    assert_eq!(image_type_to_mime(ImageType::Ico), "image/x-icon");
    assert_eq!(image_type_to_mime(ImageType::Ilbm), "image/ilbm");
    assert_eq!(image_type_to_mime(ImageType::Jxl), "image/jxl");
    assert_eq!(image_type_to_mime(ImageType::Ktx2), "image/ktx2");
    assert_eq!(
      image_type_to_mime(ImageType::Pnm),
      "image/x-portable-anymap"
    );
    assert_eq!(
      image_type_to_mime(ImageType::Psd),
      "image/vnd.adobe.photoshop"
    );
    assert_eq!(image_type_to_mime(ImageType::Qoi), "image/qoi");
    assert_eq!(image_type_to_mime(ImageType::Tga), "image/x-tga");
    assert_eq!(image_type_to_mime(ImageType::Vtf), "image/x-vtf");
    assert_eq!(
      image_type_to_mime(ImageType::Heif(imagesize::Compression::Hevc)),
      "image/heic"
    );
    assert_eq!(
      image_type_to_mime(ImageType::Heif(imagesize::Compression::Av1)),
      "image/heif"
    );
  }

  #[test]
  fn test_transcode_utf16le_no_bom() {
    let data: Vec<u8> = "hello world"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&data), Some(b"hello world".to_vec()));
    assert_eq!(
      normalize_utf16_text("text/html", &data),
      Some((
        "text/html;charset=utf-8".to_string(),
        b"hello world".to_vec()
      ))
    );
  }

  #[test]
  fn test_transcode_utf16be_no_bom() {
    let data: Vec<u8> = "hello world"
      .encode_utf16()
      .flat_map(|u| u.to_be_bytes())
      .collect();
    assert_eq!(transcode_utf16(&data), Some(b"hello world".to_vec()));
  }

  #[test]
  fn test_transcode_utf16_with_boms() {
    let mut le = vec![0xFF, 0xFE];
    le.extend("hi".encode_utf16().flat_map(|u| u.to_le_bytes()));
    assert_eq!(transcode_utf16(&le), Some(b"hi".to_vec()));
    let mut be = vec![0xFE, 0xFF];
    be.extend("hi".encode_utf16().flat_map(|u| u.to_be_bytes()));
    assert_eq!(transcode_utf16(&be), Some(b"hi".to_vec()));
  }

  #[test]
  fn test_transcode_utf16_non_ascii() {
    // 'é' has a nonzero high byte while the rest is ASCII.
    let data: Vec<u8> = "café"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&data), Some("café".as_bytes().to_vec()));
  }

  #[test]
  fn test_transcode_rejects_non_utf16() {
    assert_eq!(normalize_utf16_text("text/plain", b"hello world"), None);
    assert_eq!(transcode_utf16(b"hello world"), None);
    assert_eq!(transcode_utf16(&[0x01, 0x00, 0x02]), None);
    assert_eq!(
      normalize_utf16_text("application/octet-stream", &[
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07
      ]),
      None
    );
  }

  #[test]
  fn test_transcode_utf16_surrogate_pair() {
    let data: Vec<u8> = "hello 😀 world"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(
      transcode_utf16(&data),
      Some("hello 😀 world".as_bytes().to_vec())
    );
  }

  #[test]
  fn test_utf16_declared_charset_needs_no_sniff_evidence() {
    // Explicit charset works even when too short to sniff.
    let data: Vec<u8> =
      "hi".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    assert_eq!(
      normalize_utf16_text("text/html;charset=UTF-16LE", &data),
      Some(("text/html;charset=utf-8".to_string(), b"hi".to_vec()))
    );
    assert_eq!(normalize_utf16_text("text/plain", &data), None);
    assert_eq!(
      normalize_utf16_text("application/json;charset=UTF-16LE", &data),
      Some(("application/json;charset=utf-8".to_string(), b"hi".to_vec()))
    );
    // Generic utf-16 is often LE on clipboards, so rely on BOM or sniff.
    for long in [
      "hello world"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect::<Vec<u8>>(),
      "hello world"
        .encode_utf16()
        .flat_map(|u| u.to_be_bytes())
        .collect::<Vec<u8>>(),
    ] {
      assert_eq!(
        normalize_utf16_text("text/plain;charset=utf-16", &long),
        Some((
          "text/plain;charset=utf-8".to_string(),
          b"hello world".to_vec()
        ))
      );
    }
    // Honor a UTF-16 BOM even under utf-8 (Firefox writes X11 HTML like this).
    let mut bom_le = vec![0xFF, 0xFE];
    bom_le.extend(data.iter().copied());
    assert_eq!(
      normalize_utf16_text("text/plain;charset=utf-8", &bom_le),
      Some(("text/plain;charset=utf-8".to_string(), b"hi".to_vec()))
    );
    // Under an 8-bit charset, FF FE are literal bytes.
    assert_eq!(
      normalize_utf16_text("text/plain;charset=iso-8859-1", &bom_le),
      None
    );
    // Contradictory BOM is rejected.
    assert_eq!(
      normalize_utf16_text("text/plain;charset=UTF-16BE", &[
        0xFF, 0xFE, 0x68, 0x00
      ]),
      None
    );
    // Noncharacters are rejected even with an explicit charset.
    let nonchar: Vec<u8> = "a\u{fffe}b"
      .encode_utf16()
      .flat_map(|u| u.to_be_bytes())
      .collect();
    assert_eq!(
      normalize_utf16_text("text/plain;charset=UTF-16BE", &nonchar),
      None
    );
  }

  #[test]
  fn test_utf16_never_rewrites_binary_mimes() {
    let data: Vec<u8> = "hello world"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(normalize_utf16_text("image/png", &data), None);
    assert_eq!(
      normalize_utf16_text("application/octet-stream", &data),
      None
    );
  }

  #[test]
  fn test_transcode_utf16_rejects_invalid() {
    // Unpaired surrogate and odd trailing byte.
    assert_eq!(transcode_utf16(&[0xFF, 0xFE, 0x3D, 0xD8]), None);
    let mut odd = vec![0xFF, 0xFE];
    odd.extend("hi".encode_utf16().flat_map(|u| u.to_le_bytes()));
    odd.push(0x41);
    assert_eq!(transcode_utf16(&odd), None);
  }

  #[test]
  fn test_sniffed_utf16_rejects_controls() {
    // Reject NUL-padded control bytes.
    let controls: Vec<u8> = (1u16..=6).flat_map(|u| u.to_le_bytes()).collect();
    assert_eq!(transcode_utf16(&controls), None);
    assert_eq!(normalize_utf16_text("text/plain", &controls), None);
    let del_text = "a\u{7f}b\u{7f}c\u{7f}d\u{7f}";
    let del_data: Vec<u8> = del_text
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&del_data), None);
    let c1_text = "a\u{85}b\u{85}c\u{85}d\u{85}";
    let c1_data: Vec<u8> = c1_text
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&c1_data), None);
    // Keep ordinary whitespace controls.
    let ws_text = "a\tb\nc\rd\u{b}e\u{c}f\tg\n";
    let ws_data: Vec<u8> = ws_text
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&ws_data), Some(ws_text.as_bytes().to_vec()));
    // Explicit charset still decodes ESC.
    let esc_text = "a\u{1b}bcdefg";
    let esc_data: Vec<u8> = esc_text
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(transcode_utf16(&esc_data), None);
    assert_eq!(
      normalize_utf16_text("text/plain;charset=UTF-16LE", &esc_data),
      Some((
        "text/plain;charset=utf-8".to_string(),
        esc_text.as_bytes().to_vec()
      ))
    );
  }

  #[test]
  fn test_normalize_unlabeled_payload() {
    let utf16le: Vec<u8> = "hello world"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(
      normalize_unlabeled_payload(&utf16le),
      (Some("text/plain".to_string()), b"hello world".to_vec())
    );
    assert_eq!(
      normalize_unlabeled_payload(b"hello world"),
      (Some("text/plain".to_string()), b"hello world".to_vec())
    );
    // Known binary types skip UTF-16 sniffing.
    let png: &[u8] = &[
      0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
      0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
      0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE,
    ];
    assert_eq!(
      normalize_unlabeled_payload(png),
      (Some("image/png".to_string()), png.to_vec())
    );
    // Rejected binary stays unlabeled and unchanged.
    let controls: Vec<u8> = (1u16..=6).flat_map(|u| u.to_le_bytes()).collect();
    assert_eq!(normalize_unlabeled_payload(&controls), (None, controls));
  }

  #[test]
  fn test_normalize_text_payload_pipeline() {
    // UTF-16 under an X11 atom normalizes to text/plain;charset=utf-8
    let data: Vec<u8> = "café"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(
      normalize_text_payload("UTF8_STRING", &data),
      (
        "text/plain;charset=utf-8".to_string(),
        "café".as_bytes().to_vec()
      )
    );
    // Must be idempotent across watch and store.
    let (once_mime, once) =
      normalize_text_payload("text/html;charset=UTF-16LE", &data);
    assert_eq!(normalize_text_payload(&once_mime, &once), (once_mime, once));
    let bin = b"hello world".to_vec();
    assert_eq!(
      normalize_text_payload("application/octet-stream", &bin),
      ("application/octet-stream".to_string(), bin)
    );
    // Empty labels fall back to detection.
    assert_eq!(
      normalize_text_payload("", &data),
      ("text/plain".to_string(), "café".as_bytes().to_vec())
    );
    assert_eq!(
      normalize_text_payload("  ", b"hello world"),
      ("text/plain".to_string(), b"hello world".to_vec())
    );
    let controls: Vec<u8> = (1u16..=6).flat_map(|u| u.to_le_bytes()).collect();
    assert_eq!(
      normalize_text_payload("", &controls),
      (String::new(), controls)
    );
  }

  #[test]
  fn test_normalize_case_insensitive_declared_charsets() {
    let data: Vec<u8> = "café"
      .encode_utf16()
      .flat_map(|u| u.to_le_bytes())
      .collect();
    assert_eq!(
      normalize_text_payload("Text/Plain; Charset=\"UTF-16LE\"", &data),
      (
        "Text/Plain;charset=utf-8".to_string(),
        "café".as_bytes().to_vec()
      )
    );
    assert_eq!(
      normalize_text_payload("text/plain;charset=iso-8859-1", b"caf\xe9"),
      (
        "text/plain;charset=utf-8".to_string(),
        "café".as_bytes().to_vec()
      )
    );
    assert_eq!(
      normalize_text_payload("text/plain;charset=latin-1", b"caf\xe9"),
      (
        "text/plain;charset=utf-8".to_string(),
        "café".as_bytes().to_vec()
      )
    );
    // Skip Latin-1 conversion after STRING has already decoded UTF-16
    assert_eq!(
      normalize_text_payload("STRING", &data),
      (
        "text/plain;charset=utf-8".to_string(),
        "café".as_bytes().to_vec()
      )
    );
  }

  fn offered(types: &[&str]) -> Vec<String> {
    types.iter().map(|s| (*s).to_string()).collect()
  }

  #[test]
  fn test_select_primary_any_policy() {
    // Keep offer order unless an image, wrapper, or legacy atom rule applies.
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "text/plain"]), "any").unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "UTF8_STRING"]), "any").unwrap(),
      "UTF8_STRING"
    );
    assert_eq!(
      select_primary_mime(&offered(&["TEXT", "text/plain"]), "any").unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&["COMPOUND_TEXT", "UTF8_STRING"]), "any")
        .unwrap(),
      "UTF8_STRING"
    );
    // Atom-only offers still select in offer order.
    assert_eq!(
      select_primary_mime(&offered(&["STRING"]), "any").unwrap(),
      "STRING"
    );
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "TEXT"]), "any").unwrap(),
      "STRING"
    );
    assert_eq!(
      select_primary_mime(&offered(&["text/uri-list", "text/plain"]), "any")
        .unwrap(),
      "text/uri-list"
    );
    // Images beat text in `any` for browser Copy Image offers.
    assert_eq!(
      select_primary_mime(&offered(&["text/plain", "image/png"]), "any")
        .unwrap(),
      "image/png"
    );
    assert_eq!(
      select_primary_mime(&offered(&["text/html", "image/png"]), "any")
        .unwrap(),
      "image/png"
    );
    // Plain text beats uri-list after HTML.
    assert_eq!(
      select_primary_mime(
        &offered(&["text/html", "text/uri-list", "text/plain;charset=utf-8"]),
        "any"
      )
      .unwrap(),
      "text/plain;charset=utf-8"
    );
    assert_eq!(
      select_primary_mime(&offered(&["text/html", "text/plain"]), "any")
        .unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&["text/html"]), "any").unwrap(),
      "text/html"
    );
    // Media-type comparisons are case-insensitive.
    assert_eq!(
      select_primary_mime(&offered(&["TEXT/HTML", "IMAGE/PNG"]), "any")
        .unwrap(),
      "IMAGE/PNG"
    );
    assert_eq!(
      select_primary_mime(&offered(&["Text/Html", "Text/Plain"]), "any")
        .unwrap(),
      "Text/Plain"
    );
    assert_eq!(select_primary_mime(&[], "any"), None);
    // First plain-text offer wins in offer order.
    assert_eq!(
      select_primary_mime(
        &offered(&["text/plain;charset=utf-8", "text/plain"]),
        "any"
      )
      .unwrap(),
      "text/plain;charset=utf-8"
    );
  }

  #[test]
  fn test_select_primary_skips_non_content_and_auxiliary() {
    assert_eq!(
      select_primary_mime(
        &offered(&["chromium/x-internal-source-rfh-token", "text/plain"]),
        "any"
      )
      .unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&["SAVE_TARGETS", "image/png"]), "any")
        .unwrap(),
      "image/png"
    );
    assert_eq!(
      select_primary_mime(
        &offered(&["text/_moz_htmlcontext", "text/plain"]),
        "any"
      )
      .unwrap(),
      "text/plain"
    );
    // A leading Mozilla auxiliary counts as an HTML wrapper.
    assert_eq!(
      select_primary_mime(
        &offered(&["text/_moz_htmlcontext", "text/uri-list", "text/plain"]),
        "any"
      )
      .unwrap(),
      "text/plain"
    );
    // Fall back to auxiliary types when nothing else is offered.
    assert_eq!(
      select_primary_mime(&offered(&["text/_moz_htmlcontext"]), "any").unwrap(),
      "text/_moz_htmlcontext"
    );
    assert_eq!(
      select_primary_mime(&offered(&["TARGETS", "TIMESTAMP"]), "any"),
      None
    );
  }

  #[test]
  fn test_select_primary_preferences() {
    assert_eq!(
      select_primary_mime(
        &offered(&["text/plain", "image/jpeg", "image/png"]),
        "image"
      )
      .unwrap(),
      "image/jpeg"
    );
    assert_eq!(
      select_primary_mime(&offered(&["text/html", "text/plain"]), "image")
        .unwrap(),
      "text/html"
    );
    assert_eq!(
      select_primary_mime(&offered(&["IMAGE/PNG"]), "image").unwrap(),
      "IMAGE/PNG"
    );
    // Allow Mozilla auxiliary text when nothing else matches `text`.
    assert_eq!(
      select_primary_mime(&offered(&["text/_moz_htmlcontext"]), "text")
        .unwrap(),
      "text/_moz_htmlcontext"
    );
    assert_eq!(select_primary_mime(&offered(&["image/png"]), "text"), None);
  }

  #[test]
  fn test_text_preference_behavior() {
    // Delegate `text` to wl-clipboard-rs, which prefers UTF8_STRING.
    assert_eq!(
      select_primary_mime(
        &offered(&["text/html", "UTF8_STRING", "text/plain"]),
        "text"
      )
      .unwrap(),
      "UTF8_STRING"
    );
    assert_eq!(
      select_primary_mime(
        &offered(&["text/html", "image/png", "text/plain"]),
        "any"
      )
      .unwrap(),
      "image/png"
    );
    // Legacy STRING must not beat text/plain under `text`.
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "text/plain"]), "text").unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "TEXT"]), "text").unwrap(),
      "STRING"
    );
  }

  #[test]
  fn test_select_primary_legacy_atom_edges() {
    // Leading legacy atoms do not yield to HTML or uri-list.
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "text/html"]), "any").unwrap(),
      "STRING"
    );
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "text/uri-list"]), "any")
        .unwrap(),
      "STRING"
    );
    // Plain text still beats both HTML and a legacy atom.
    assert_eq!(
      select_primary_mime(
        &offered(&["text/html", "STRING", "text/plain"]),
        "any"
      )
      .unwrap(),
      "text/plain"
    );
    // Fall back to a legacy atom over leading HTML.
    assert_eq!(
      select_primary_mime(&offered(&["text/html", "STRING"]), "any").unwrap(),
      "STRING"
    );
    assert_eq!(
      select_primary_mime(&offered(&["COMPOUND_TEXT", "image/png"]), "any")
        .unwrap(),
      "image/png"
    );
    assert_eq!(
      select_primary_mime(&offered(&["COMPOUND_TEXT"]), "any").unwrap(),
      "COMPOUND_TEXT"
    );
    // Under `text`, legacy atoms yield to UTF-8 targets.
    assert_eq!(
      select_primary_mime(
        &offered(&["STRING", "text/plain;charset=utf-8"]),
        "text"
      )
      .unwrap(),
      "text/plain;charset=utf-8"
    );
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "UTF8_STRING"]), "text")
        .unwrap(),
      "UTF8_STRING"
    );
    // Keep legacy atom when it is the only text offer.
    assert_eq!(
      select_primary_mime(&offered(&["STRING", "image/png"]), "text").unwrap(),
      "STRING"
    );
  }

  #[test]
  fn test_persist_marker_is_non_content() {
    let marker = STASH_PERSIST_MARKER_BASE;
    assert!(is_stash_persist_marker(marker));
    // Older parameterized marker spellings still match via mime_base.
    assert!(is_stash_persist_marker(
      "application/x-stash-persist;instance=0123456789abcdef"
    ));
    assert!(is_stash_persist_marker(STASH_PERSIST_MARKER_BASE));
    assert!(is_non_content_mime(marker));
    assert!(!is_stash_persist_marker(
      "application/x-stash-persist-other"
    ));
    assert!(!is_stash_persist_marker("text/plain"));
    // Never pick the marker over real targets.
    assert_eq!(select_primary_mime(&offered(&[marker]), "any"), None);
    assert_eq!(
      select_primary_mime(&offered(&[marker, "text/plain"]), "any").unwrap(),
      "text/plain"
    );
    assert_eq!(
      select_primary_mime(&offered(&[marker, "UTF8_STRING"]), "text").unwrap(),
      "UTF8_STRING"
    );
  }
}
