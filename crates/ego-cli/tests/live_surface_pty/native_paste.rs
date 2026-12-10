//! Real native text-paste producer. Console input records do not carry VT
//! bracketed-paste events, so the Windows child must read the OS clipboard.

use super::*;

pub(super) fn lock() -> fd_lock::RwLock<std::fs::File> {
    fd_lock::RwLock::new(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(std::env::temp_dir().join("ego-live-surface-text-paste.lock"))
            .expect("open cross-process pasteboard fixture lock"),
    )
}

// Keep the caller's lock guard and this producer alive until the child exits:
// another process must not replace the pasteboard before the child reads it.
pub(super) struct TextPaste {
    clipboard: arboard::Clipboard,
    original: Option<String>,
}

impl TextPaste {
    pub(super) fn new() -> Self {
        use clipboard_win::{Clipboard, EnumFormats, formats};
        let original = {
            let _clipboard = Clipboard::new_attempts(10).expect("inspect native pasteboard");
            let formats = EnumFormats::new().collect::<Vec<_>>();
            assert!(
                formats.iter().all(|format| matches!(
                    *format,
                    formats::CF_UNICODETEXT
                        | formats::CF_TEXT
                        | formats::CF_OEMTEXT
                        | formats::CF_LOCALE
                )),
                "native text-paste fixture requires empty or plain-text clipboard, not {formats:?}"
            );
            if formats.contains(&formats::CF_UNICODETEXT) {
                Some(clipboard_win::get(formats::Unicode).expect("save native clipboard text"))
            } else {
                assert!(
                    formats.is_empty(),
                    "clipboard has no restorable Unicode text"
                );
                None
            }
        };
        Self {
            clipboard: arboard::Clipboard::new().expect("open native text-paste producer"),
            original,
        }
    }

    pub(super) fn paste(&mut self, input: &mut PtyWriter, text: &str) {
        self.clipboard
            .set_text(text)
            .expect("set real native clipboard text");
        let observed: String = clipboard_win::get_clipboard(clipboard_win::formats::Unicode)
            .expect("read back native clipboard producer");
        assert_eq!(
            observed, text,
            "native clipboard producer changed the payload"
        );
        input.write_all(b"\x16").expect("native Ctrl+V");
        input.flush().expect("native paste flush");
    }
}

impl Drop for TextPaste {
    fn drop(&mut self) {
        let restored = match self.original.take() {
            Some(text) => self.clipboard.set_text(text),
            None => self.clipboard.clear(),
        };
        if let Err(error) = restored {
            if std::thread::panicking() {
                eprintln!("native clipboard restoration failed: {error}");
            } else {
                panic!("native clipboard restoration failed: {error}");
            }
        }
    }
}
