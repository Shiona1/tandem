//! Clipboard file-list round-trips on a real desktop.
//!
//! Ignored by default because it replaces the user's clipboard and starts
//! global hooks. Run with:
//!
//! ```powershell
//! cargo test -p tandem-platform-windows --test clipboard_files -- --ignored --nocapture
//! ```

#![cfg(windows)]

use std::time::Duration;

use tandem_core::clipboard::{ClipboardKind, ClipboardSnapshot};
use tandem_platform::{Platform, PlatformEvent};
use tandem_platform_windows::Win32Platform;

#[test]
#[ignore = "replaces the real clipboard"]
fn clipboard_files_roundtrip() {
    let platform = Win32Platform::start().expect("platform starts");
    let path = std::env::temp_dir().join(format!("tandem-clip-{}.txt", std::process::id()));
    std::fs::write(&path, b"clipboard test").unwrap();

    let snapshot = ClipboardSnapshot::from_bytes(
        ClipboardKind::Files,
        path.to_string_lossy().as_bytes().to_vec(),
    );
    platform.write_clipboard(&snapshot).expect("write files");
    std::thread::sleep(Duration::from_millis(150));

    let read = platform.read_clipboard().expect("read files");
    assert_eq!(read.kind, ClipboardKind::Files);
    let text = String::from_utf8_lossy(&read.data);
    assert!(
        text.to_lowercase().contains("tandem-clip-"),
        "clipboard did not contain our file: {text}"
    );

    // --- Multi-file, Unicode, echo suppression ---------------------------

    // The event receiver is single-owner; take it before writing so we can
    // observe whether the listener suppresses our own clipboard write.
    let mut events = platform.take_events().expect("events are available");

    let dir = std::env::temp_dir().join(format!("tandem-clip-{}-multi", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let names = ["one.txt", "два файла.txt", "three 3.dat"];
    let mut paths = Vec::new();
    for name in names {
        let file = dir.join(name);
        std::fs::write(&file, name.as_bytes()).unwrap();
        paths.push(file);
    }
    let expected: Vec<String> = paths
        .iter()
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    let payload = expected.join("\n").into_bytes();
    let snapshot = ClipboardSnapshot::from_bytes(ClipboardKind::Files, payload.clone());

    platform
        .write_clipboard(&snapshot)
        .expect("write multi-file list");
    // The listener debounces WM_CLIPBOARDUPDATE by 80 ms; give it room to read
    // our own write and (must) suppress it.
    std::thread::sleep(Duration::from_millis(600));
    let mut echoed = false;
    while let Ok(event) = events.try_recv() {
        if let PlatformEvent::ClipboardChanged { snapshot: seen, .. } = event {
            if seen.hash == snapshot.hash {
                echoed = true;
            }
        }
    }
    assert!(!echoed, "listener echoed our own file write");

    let first = platform.read_clipboard().expect("read multi-file list");
    assert_eq!(first.kind, ClipboardKind::Files);
    assert_eq!(
        first.data,
        payload,
        "write/read serialization is not stable: {:?}",
        String::from_utf8_lossy(&first.data)
    );
    assert_eq!(
        first.hash, snapshot.hash,
        "a second read of our own write must hash-match for echo suppression"
    );

    // Reading twice must be deterministic (no ordering or terminator drift).
    let second = platform.read_clipboard().expect("second read");
    assert_eq!(second.kind, first.kind);
    assert_eq!(second.hash, first.hash);
    assert_eq!(second.data, first.data);

    // More than 64 files must survive: the old code silently truncated at 64.
    let many_dir = dir.join("many");
    std::fs::create_dir_all(&many_dir).unwrap();
    let mut many = Vec::new();
    for index in 0..80 {
        let file = many_dir.join(format!("f{index:03}.txt"));
        std::fs::write(&file, b"x").unwrap();
        many.push(file.to_string_lossy().into_owned());
    }
    let many_payload = many.join("\n").into_bytes();
    platform
        .write_clipboard(&ClipboardSnapshot::from_bytes(
            ClipboardKind::Files,
            many_payload.clone(),
        ))
        .expect("write 80 files");
    std::thread::sleep(Duration::from_millis(150));
    let many_read = platform.read_clipboard().expect("read 80 files");
    assert_eq!(many_read.kind, ClipboardKind::Files);
    assert_eq!(many_read.data, many_payload, "80-file list was truncated");

    for path in &paths {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(path);
}
