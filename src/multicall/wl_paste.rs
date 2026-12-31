// https://wayland.freedesktop.org/docs/html/apa.html#protocol-spec-wl_data_device
// https://docs.rs/wl-clipboard-rs/latest/wl_clipboard_rs
// https://github.com/YaLTeR/wl-clipboard-rs/blob/master/wl-clipboard-rs-tools/src/bin/wl_paste.rs
use std::{
  collections::hash_map::DefaultHasher,
  hash::{Hash, Hasher},
  io::{self, Read, Write},
  process::{Command, Stdio},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  thread,
  time::{Duration, Instant},
};

use clap::{ArgAction, Parser};
use color_eyre::eyre::{Context, Result, bail};
use log::LevelFilter;
use wl_clipboard_rs::{
  paste::{
    ClipboardType as PasteClipboardType,
    Error as PasteError,
    MimeType as PasteMimeType,
    Seat as PasteSeat,
    get_contents,
    get_mime_types_ordered,
  },
  watch::ClipboardEvent,
};

// Minimum interval between watch-command runs.
const WATCH_DEBOUNCE_INTERVAL_MS: u64 = 1000;

// Maximum clipboard content size to prevent memory exhaustion (100MB)
const MAX_CLIPBOARD_SIZE: usize = 100 * 1024 * 1024;

#[derive(Parser, Debug)]
#[command(
  name = "wl-paste",
  about = "Paste clipboard contents on Wayland.",
  version,
  disable_help_subcommand = true
)]
struct WlPasteArgs {
  /// List the offered MIME types instead of pasting
  #[arg(short = 'l', long = "list-types", action = ArgAction::SetTrue)]
  list_types: bool,

  /// Use the "primary" clipboard
  #[arg(short = 'p', long = "primary", action = ArgAction::SetTrue)]
  primary: bool,

  /// Do not append a newline character
  #[arg(short = 'n', long = "no-newline", action = ArgAction::SetTrue)]
  no_newline: bool,

  /// Pick the seat to work with
  #[arg(short = 's', long = "seat")]
  seat: Option<String>,

  /// Request the given MIME type instead of inferring the MIME type
  #[arg(short = 't', long = "type")]
  mime_type: Option<String>,

  /// Enable verbose logging
  #[arg(short = 'v', long = "verbose", action = ArgAction::Count)]
  verbose: u8,

  /// Watch for clipboard changes and run a command
  #[arg(
    short = 'w',
    long = "watch",
    num_args = 1..,
    allow_hyphen_values = true
  )]
  watch: Option<Vec<String>>,
}

fn get_paste_mime_type(mime_arg: Option<&str>) -> PasteMimeType<'_> {
  match mime_arg {
    None | Some("text" | "autodetect") => PasteMimeType::Text,
    Some("any") => PasteMimeType::Any,
    Some(other) => PasteMimeType::Specific(other),
  }
}

fn init_logger(verbose: u8) {
  let level = match verbose {
    0 => LevelFilter::Warn,
    1 => LevelFilter::Info,
    2 => LevelFilter::Debug,
    _ => LevelFilter::Trace,
  };
  let _ = env_logger::Builder::new().filter_level(level).try_init();
}

fn handle_list_types(
  clipboard: PasteClipboardType,
  seat: PasteSeat,
) -> Result<()> {
  match get_mime_types_ordered(clipboard, seat) {
    Ok(types) => {
      for mime_type in types {
        println!("{mime_type}");
      }

      Ok(())
    },
    Err(PasteError::NoSeats) => {
      bail!("no seats available (is a Wayland compositor running?)");
    },
    Err(e) => {
      bail!("failed to list types: {e}");
    },
  }
}

enum WatchMsg {
  Fetched(Vec<u8>),
  Cleared,
  // Selection lacked the requested -t type, so skip quietly.
  Ignored,
  Failed(String),
}

// Drive Watcher on a blocking thread and recreate it with backoff on errors.
fn run_paste_watcher(
  tx: std::sync::mpsc::Sender<WatchMsg>,
  clipboard: wl_clipboard_rs::watch::ClipboardType,
  seat_name: Option<String>,
  mime_arg: Option<String>,
) {
  let mut backoff = Duration::from_millis(500);
  loop {
    let seat = match seat_name.as_deref() {
      Some(name) => PasteSeat::Specific(name),
      None => PasteSeat::Unspecified,
    };
    // Compositors may omit an initial event when empty, so emit Cleared.
    let paste_clipboard = match clipboard {
      wl_clipboard_rs::watch::ClipboardType::Primary => {
        PasteClipboardType::Primary
      },
      _ => PasteClipboardType::Regular,
    };
    match get_mime_types_ordered(paste_clipboard, seat) {
      Ok(types) if !types.is_empty() => {},
      Ok(_) => {
        if tx.send(WatchMsg::Cleared).is_err() {
          return;
        }
      },
      Err(PasteError::ClipboardEmpty) => {
        if tx.send(WatchMsg::Cleared).is_err() {
          return;
        }
      },
      Err(_) => {},
    }
    let mut watcher =
      match wl_clipboard_rs::watch::Watcher::new(clipboard, seat) {
        Ok(watcher) => watcher,
        Err(e) => {
          if tx.send(WatchMsg::Failed(e.to_string())).is_err() {
            return;
          }
          thread::sleep(backoff);
          backoff = (backoff * 2).min(Duration::from_secs(30));
          continue;
        },
      };
    loop {
      match watcher.next_event() {
        Ok(Some(ClipboardEvent::Changed {
          mime_types,
          mut offer,
          ..
        })) => {
          // Reset backoff only after a delivered event.
          backoff = Duration::from_millis(500);
          // Use the shared policy for any/text and exact matching for -t.
          let fetched = match mime_arg.as_deref() {
            None | Some("any") => {
              crate::commands::watch::fetch_from_offer(
                &mut offer,
                &mime_types,
                "any",
                MAX_CLIPBOARD_SIZE,
                None,
              )
            },
            Some("text" | "autodetect") => {
              crate::commands::watch::fetch_from_offer(
                &mut offer,
                &mime_types,
                "text",
                MAX_CLIPBOARD_SIZE,
                None,
              )
            },
            Some(other) => {
              match mime_types.iter().find(|mime| mime.as_str() == other) {
                Some(mime) => {
                  crate::commands::watch::read_offer_timed(
                    &mut offer,
                    mime,
                    MAX_CLIPBOARD_SIZE,
                    std::time::Instant::now()
                      + crate::commands::watch::READ_TIMEOUT,
                    None,
                  )
                  .map(|buf| (buf, mime.clone()))
                },
                None => {
                  if tx.send(WatchMsg::Ignored).is_err() {
                    return;
                  }
                  continue;
                },
              }
            },
          };
          let msg = match fetched {
            Ok((bytes, _mime)) if bytes.len() > MAX_CLIPBOARD_SIZE => {
              WatchMsg::Failed(format!(
                "clipboard content exceeds maximum size of {} bytes",
                MAX_CLIPBOARD_SIZE
              ))
            },
            Ok((bytes, _mime)) => WatchMsg::Fetched(bytes),
            Err(e) => WatchMsg::Failed(e),
          };
          if tx.send(msg).is_err() {
            return;
          }
        },
        Ok(Some(ClipboardEvent::Cleared { .. })) => {
          backoff = Duration::from_millis(500);
          if tx.send(WatchMsg::Cleared).is_err() {
            return;
          }
        },
        Ok(None) => break,
        Err(e) => {
          if tx.send(WatchMsg::Failed(e.to_string())).is_err() {
            return;
          }
          break;
        },
      }
    }

    thread::sleep(backoff);
    backoff = (backoff * 2).min(Duration::from_secs(30));
  }
}

// Drop a leading `--` so `wl-paste -w -- cmd` works like getopt.
fn strip_watch_separator(raw: &[String]) -> Vec<String> {
  match raw.first().map(String::as_str) {
    Some("--") => raw[1..].to_vec(),
    _ => raw.to_vec(),
  }
}

fn handle_watch_mode(
  args: &WlPasteArgs,
  clipboard: PasteClipboardType,
  seat: PasteSeat,
) -> Result<()> {
  let watch_args = strip_watch_separator(args.watch.as_ref().unwrap());
  if watch_args.is_empty() {
    bail!("a value is required for '--watch <WATCH>...' but none was supplied");
  }

  log::info!("starting clipboard watch mode");

  let shutdown = Arc::new(AtomicBool::new(false));

  // Set up signal handler for graceful shutdown
  let shutdown_clone = shutdown.clone();
  ctrlc::set_handler(move || {
    log::info!("received shutdown signal, stopping watch mode");
    shutdown_clone.store(true, Ordering::SeqCst);
  })
  .context("failed to set signal handler")?;

  let watch_clipboard = match clipboard {
    PasteClipboardType::Regular => {
      wl_clipboard_rs::watch::ClipboardType::Regular
    },
    PasteClipboardType::Primary => {
      wl_clipboard_rs::watch::ClipboardType::Primary
    },
  };
  let seat_name = match seat {
    PasteSeat::Unspecified => None,
    PasteSeat::Specific(name) => Some(name.to_owned()),
  };
  let (tx, rx) = std::sync::mpsc::channel::<WatchMsg>();
  let mime_arg_owned = args.mime_type.clone();
  thread::Builder::new()
    .name("wl-paste-watcher".to_string())
    .spawn(move || {
      run_paste_watcher(tx, watch_clipboard, seat_name, mime_arg_owned)
    })
    .context("failed to spawn clipboard watcher thread")?;

  let debounce_interval = Duration::from_millis(WATCH_DEBOUNCE_INTERVAL_MS);
  let mut last_content_hash: Option<u64> = None;
  let mut pending: Option<(u64, Vec<u8>)> = None;
  // Backdate so the initial selection runs immediately.
  let mut last_change_time = Instant::now()
    .checked_sub(debounce_interval)
    .unwrap_or_else(Instant::now);

  loop {
    if shutdown.load(Ordering::SeqCst) {
      log::info!("shutting down watch mode");
      break Ok(());
    }

    if last_change_time.elapsed() >= debounce_interval
      && let Some((hash, content)) = pending.take()
    {
      last_content_hash = Some(hash);
      last_change_time = Instant::now();
      log::info!("clipboard content changed, executing watch command");
      if let Err(e) = execute_watch_command(&watch_args, &content) {
        log::error!("failed to execute watch command: {e}");
        // Continue watching even if command fails
      }
      continue;
    }

    let incoming = match rx.recv_timeout(Duration::from_millis(100)) {
      Ok(WatchMsg::Fetched(bytes)) => Some(bytes),
      // Run with empty stdin on empty startup and clears, matching wl-paste.
      Ok(WatchMsg::Cleared) => Some(Vec::new()),
      Ok(WatchMsg::Ignored) => {
        // Drop any pending payload so stale content does not run later.
        pending = None;
        None
      },
      Ok(WatchMsg::Failed(e)) => {
        log::error!("clipboard watch error: {e}");
        // Drop any pending payload so stale content does not run later.
        pending = None;
        None
      },
      Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
      Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
        log::error!("clipboard watcher producer thread exited");
        break Ok(());
      },
    };

    if let Some(bytes) = incoming {
      let hash = hash_content(&bytes);
      let already_pending = pending
        .as_ref()
        .is_some_and(|(pending_hash, _)| *pending_hash == hash);
      if already_pending {
      } else if last_content_hash == Some(hash) {
        // Drop stale pending content if the clipboard reverted.
        pending = None;
      } else {
        pending = Some((hash, bytes));
      }
    }
  }
}

fn hash_content(content: &[u8]) -> u64 {
  let mut hasher = DefaultHasher::new();
  content.hash(&mut hasher);
  hasher.finish()
}

fn validate_command_name(cmd: &str) -> Result<()> {
  if cmd.is_empty() {
    bail!("command name cannot be empty");
  }
  Ok(())
}

fn execute_watch_command(watch_args: &[String], content: &[u8]) -> Result<()> {
  if watch_args.is_empty() {
    bail!("watch command cannot be empty");
  }

  // Validate command name for security
  validate_command_name(&watch_args[0])?;

  let mut cmd = Command::new(&watch_args[0]);
  if watch_args.len() > 1 {
    cmd.args(&watch_args[1..]);
  }

  // Set on the child only so env reads in the watcher thread cannot race.
  cmd.env(
    "STASH_CLIPBOARD_STATE",
    if content.is_empty() { "nil" } else { "data" },
  );

  if content.is_empty() {
    // Run command with /dev/null as stdin
    cmd.stdin(Stdio::null());
    match cmd.status() {
      Ok(status) => {
        if !status.success() {
          log::warn!("watch command exited with status: {status}");
        }
      },
      Err(e) => {
        bail!("failed to run command: {e}");
      },
    }
    return Ok(());
  }

  // Spawn the command with the content as stdin
  cmd.stdin(Stdio::piped());

  let mut child = cmd.spawn()?;

  // Always wait so commands that close stdin early do not leave zombies.
  let write_result = if let Some(mut stdin) = child.stdin.take() {
    stdin.write_all(content)
  } else {
    Ok(())
  };

  match child.wait() {
    Ok(status) => {
      if !status.success() {
        log::warn!("watch command exited with status: {status}");
      }
      if let Err(e) = write_result {
        bail!("failed to write to command stdin: {e}");
      }
    },
    Err(e) => {
      bail!("failed to wait for command: {e}");
    },
  }

  Ok(())
}

// Classify text via wl-clipboard-rs (or UTF-8 validity if MIME is empty).
fn is_text_output(selected_mime_type: &str, buf: &[u8]) -> bool {
  if selected_mime_type.is_empty() {
    std::str::from_utf8(buf).is_ok()
  } else {
    // Check mime_base because utils::is_text misses parameterized XML.
    wl_clipboard_rs::utils::is_text(selected_mime_type)
      || crate::mime::mime_base(selected_mime_type) == "application/xml"
  }
}

fn handle_regular_paste(
  args: &WlPasteArgs,
  clipboard: PasteClipboardType,
  seat: PasteSeat,
) -> Result<()> {
  // Select from ordered offers when no explicit type or `-t any` is given.
  let auto_select = matches!(args.mime_type.as_deref(), None | Some("any"));
  let listed_types = if auto_select {
    get_mime_types_ordered(clipboard, seat).ok()
  } else {
    None
  };
  let selected_type = listed_types
    .as_ref()
    .and_then(|types| crate::mime::select_primary_mime(types, "any").cloned());

  let mime_type = if let Some(ref best) = selected_type {
    log::debug!("auto-selecting MIME type: {best}");
    PasteMimeType::Specific(best)
  } else if auto_select && listed_types.is_some() {
    // Surface NoMimeType instead of letting Any pick a control target.
    PasteMimeType::Text
  } else {
    get_paste_mime_type(args.mime_type.as_deref())
  };

  let mut attempt = get_contents(clipboard, seat, mime_type);
  if matches!(attempt, Err(PasteError::NoMimeType)) && selected_type.is_some() {
    // Re-list and retry once if the selection changed before reading.
    if let Ok(types) = get_mime_types_ordered(clipboard, seat)
      && let Some(mime) =
        crate::mime::select_primary_mime(&types, "any").cloned()
    {
      attempt = get_contents(clipboard, seat, PasteMimeType::Specific(&mime));
    }
  }

  match attempt {
    Ok((mut reader, selected_mime_type)) => {
      let mut out = io::stdout();
      let mut buf = Vec::new();
      let mut temp_buffer = [0; 8192];

      loop {
        let bytes_read = reader
          .read(&mut temp_buffer)
          .context("failed to read clipboard")?;

        if bytes_read == 0 {
          break;
        }

        if buf.len() + bytes_read > MAX_CLIPBOARD_SIZE {
          bail!(
            "clipboard content exceeds maximum size of {} bytes",
            MAX_CLIPBOARD_SIZE
          );
        }

        buf.extend_from_slice(&temp_buffer[..bytes_read]);
      }

      if buf.is_empty() && args.no_newline {
        bail!("no content available and --no-newline specified");
      }
      if let Err(e) = out.write_all(&buf) {
        if e.kind() == io::ErrorKind::BrokenPipe {
          return Ok(());
        }
        bail!("failed to write to stdout: {e}");
      }

      // Match wl-paste by appending a newline unconditionally for text.
      let is_text_content = is_text_output(&selected_mime_type, &buf);

      if !args.no_newline
        && is_text_content
        && let Err(e) = out.write_all(b"\n")
        && e.kind() != io::ErrorKind::BrokenPipe
      {
        bail!("failed to write newline to stdout: {e}");
      }
    },
    Err(PasteError::NoSeats) => {
      bail!("no seats available (is a Wayland compositor running?)");
    },
    Err(PasteError::ClipboardEmpty) => {
      if args.no_newline {
        bail!("clipboard empty and --no-newline specified");
      }
      // Otherwise, exit successfully with no output
    },
    Err(PasteError::NoMimeType) => {
      bail!("clipboard does not contain requested MIME type");
    },
    Err(e) => {
      bail!("clipboard error: {e}");
    },
  }

  Ok(())
}

pub fn wl_paste_main() -> Result<()> {
  let args = WlPasteArgs::parse();
  init_logger(args.verbose);

  let clipboard = if args.primary {
    PasteClipboardType::Primary
  } else {
    PasteClipboardType::Regular
  };
  let seat = args
    .seat
    .as_deref()
    .map_or(PasteSeat::Unspecified, PasteSeat::Specific);

  // Handle list-types option
  if args.list_types {
    handle_list_types(clipboard, seat)?;
    return Ok(());
  }

  // Handle watch mode
  if args.watch.is_some() {
    handle_watch_mode(&args, clipboard, seat)?;
    return Ok(());
  }

  // Regular paste mode
  handle_regular_paste(&args, clipboard, seat)?;

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_get_paste_mime_type_mapping() {
    assert_eq!(
      get_paste_mime_type(None),
      PasteMimeType::Text,
      "no -t infers text"
    );
    assert_eq!(get_paste_mime_type(Some("text")), PasteMimeType::Text);
    assert_eq!(get_paste_mime_type(Some("autodetect")), PasteMimeType::Text);
    assert_eq!(get_paste_mime_type(Some("any")), PasteMimeType::Any);
    assert_eq!(
      get_paste_mime_type(Some("image/png")),
      PasteMimeType::Specific("image/png")
    );
    // Atom and keyword matching is case-sensitive, like X11 TARGETS.
    assert_eq!(
      get_paste_mime_type(Some("TEXT")),
      PasteMimeType::Specific("TEXT")
    );
    assert_eq!(
      get_paste_mime_type(Some("Any")),
      PasteMimeType::Specific("Any")
    );
  }

  #[test]
  fn test_hash_content_stability() {
    assert_eq!(hash_content(b""), hash_content(b""));
    assert_eq!(hash_content(b"abc"), hash_content(b"abc"));
    assert_ne!(hash_content(b"abc"), hash_content(b"abd"));
    assert_ne!(hash_content(b""), hash_content(b"a"));
  }

  #[test]
  fn test_strip_watch_separator() {
    let raw =
      |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
    assert_eq!(
      strip_watch_separator(&raw(&["--", "cmd", "-x"])),
      raw(&["cmd", "-x"])
    );
    assert_eq!(strip_watch_separator(&raw(&["cmd"])), raw(&["cmd"]));
    assert_eq!(strip_watch_separator(&raw(&["--"])), raw(&[]));
    // Only the first separator is dropped.
    assert_eq!(
      strip_watch_separator(&raw(&["--", "--", "cmd"])),
      raw(&["--", "cmd"])
    );
    assert_eq!(strip_watch_separator(&raw(&[])), raw(&[]));
  }

  #[test]
  fn test_is_text_output_classification() {
    let text_true = [
      "text/plain",
      "text/plain;charset=utf-8",
      "text/html",
      "text/javascript",
      "TEXT",
      "STRING",
      "UTF8_STRING",
      "application/json",
      "application/javascript",
      "application/xml",
      "application/xml;charset=utf-8",
      "image/svg+xml",
      "application/x-yaml",
      "text/csv",
    ];
    for mime in text_true {
      assert!(is_text_output(mime, b"anything"), "expected text: {mime}");
    }
    let text_false = [
      "image/png",
      "image/jpeg",
      "application/octet-stream",
      "application/x-stash-persist",
      "inode/directory",
    ];
    for mime in text_false {
      assert!(
        !is_text_output(mime, b"anything"),
        "expected binary: {mime}"
      );
    }
    // No reported type: UTF-8 validity decides.
    assert!(is_text_output("", "héllo".as_bytes()));
    assert!(!is_text_output("", &[0xFF, 0xFE, 0x00]));
    assert!(is_text_output("", b""));
  }

  #[test]
  fn test_watch_arg_parsing() {
    let parse = |args: &[&str]| {
      let mut full: Vec<String> = vec!["wl-paste".to_string()];
      full.extend(args.iter().map(|s| s.to_string()));
      WlPasteArgs::try_parse_from(full).unwrap()
    };
    let defaults = parse(&[]);
    assert!(!defaults.list_types && !defaults.primary && !defaults.no_newline);
    assert_eq!(defaults.mime_type, None);
    assert_eq!(defaults.watch, None);

    let listed = parse(&["-l", "-p"]);
    assert!(listed.list_types && listed.primary);

    let typed = parse(&["-t", "image/png", "-n"]);
    assert_eq!(typed.mime_type.as_deref(), Some("image/png"));
    assert!(typed.no_newline);

    // The watch command swallows the rest of argv, hyphens included.
    let watched = parse(&["-w", "cmd", "-x", "--flag"]);
    assert_eq!(
      watched.watch.as_deref(),
      Some(
        ["cmd".to_string(), "-x".to_string(), "--flag".to_string()].as_slice()
      )
    );

    // A literal separator is delivered as the first watch value, and
    // stripping happens in handle_watch_mode via the tested helper.
    let separated = parse(&["-w", "--", "cmd"]);
    assert_eq!(
      separated.watch.as_deref(),
      Some(["--".to_string(), "cmd".to_string()].as_slice())
    );

    // `-w` requires at least one value.
    let bare = vec!["wl-paste".to_string(), "-w".to_string()];
    assert!(WlPasteArgs::try_parse_from(bare).is_err());
  }
}
