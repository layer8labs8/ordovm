//! Text that Android's `input text` cannot type.
//!
//! That command looks up the keys of a virtual keyboard, which has only the letters of English.
//! Everything else goes through the clipboard: put the text there, press the paste key, and put
//! back what was there before. A program of its own does it, because the clipboard may only be
//! read by some users, and binder tells who asks by the process.
//!
//! The calls are those of Android 12 (API 31).

use crate::binder::Binder;
use crate::parcel::{ParcelError, ParcelReader, ParcelWriter, RemoteBinder};
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Runs [`paste`] with the text at standard input.
pub const ARG: &str = "--paste";

/// The user of `adb shell`, and its package.
const SHELL: u32 = 2000;
const SHELL_PACKAGE: &str = "com.android.shell";
const KEYCODE_PASTE: &str = "279";
const TIMEOUT: Duration = Duration::from_secs(5);
/// Browsers fetch the text a moment after the key.
const FETCHED_AFTER: Duration = Duration::from_millis(300);

// IClipboard
const SET_PRIMARY_CLIP: u32 = 1;
const CLEAR_PRIMARY_CLIP: u32 = 3;
const GET_PRIMARY_CLIP: u32 = 4;

/// Whether `input text` cannot type it: it knows only these characters, and `%s` is a space.
pub fn needed(text: &str) -> bool {
    text.contains("%s") || !text.is_ascii()
}

/// Paste `text` into what has the focus.
pub fn paste_with_a_program(text: &str) -> io::Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg(ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let sent = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(text.as_bytes()));
    let out = child.wait_with_output()?;
    match out.status.success() {
        true => sent,
        false => Err(io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string())),
    }
}

/// What the program started with [`ARG`] does.
pub fn run() -> io::Result<()> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    // SAFETY: plain system calls.
    if unsafe { libc::setgid(SHELL) != 0 || libc::setuid(SHELL) != 0 } {
        return Err(io::Error::last_os_error());
    }
    let mut binder = Binder::open()?;
    let clipboard = binder.service("clipboard")?;
    let before = call(&mut binder, clipboard, GET_PRIMARY_CLIP, &[])?;
    call(&mut binder, clipboard, SET_PRIMARY_CLIP, &clip(&text))?;
    let pressed = Command::new("/system/bin/cmd").args(["input", "keyevent", KEYCODE_PASTE]).stdin(Stdio::null()).output();
    std::thread::sleep(FETCHED_AFTER);
    match before.get(..4) {
        Some([0, 0, 0, 0]) | None => call(&mut binder, clipboard, CLEAR_PRIMARY_CLIP, &[])?,
        Some(_) => call(&mut binder, clipboard, SET_PRIMARY_CLIP, &before)?,
    };
    match pressed? {
        key if key.status.success() => Ok(()),
        key => Err(io::Error::other(String::from_utf8_lossy(&key.stderr).trim().to_string())),
    }
}

/// Call the clipboard with `clip`, if any, for the first user. The answer without its header.
fn call(binder: &mut Binder, clipboard: RemoteBinder, code: u32, clip: &[u8]) -> io::Result<Vec<u8>> {
    let mut p = ParcelWriter::request("android.content.IClipboard");
    p.data.extend_from_slice(clip);
    p.str16(Some(SHELL_PACKAGE));
    p.i32(0); // user
    let reply = binder.call(clipboard.handle, code, &p, TIMEOUT)?;
    let mut r = ParcelReader::new(&reply);
    r.exception().map_err(|e: ParcelError| io::Error::other(e.to_string()))?;
    Ok(r.rest().to_vec())
}

/// `ClipData.newPlainText(null, text)`, with the mark in front that there is one.
fn clip(text: &str) -> Vec<u8> {
    let mut p = ParcelWriter::default();
    p.i32(1);
    // ClipDescription
    p.i32(1); // the label is not styled
    p.str8(None);
    p.i32(1); // one type
    p.str16(Some("text/plain"));
    p.i32(-1); // extras
    p.i64(0); // time
    p.i32(0); // not styled
    p.i32(1); // not classified
    p.i32(0); // confidences: none
    p.i32(0); // icon
    // ClipData.Item
    p.i32(1);
    p.i32(1); // not styled
    p.str8(Some(text));
    p.str8(None); // HTML
    for _ in ["intent", "address", "activity", "links"] {
        p.i32(0);
    }
    p.data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_keyboard_does_not_have_is_pasted() {
        assert!(!needed("Hello, 100% sure\n~`{}"));
        assert!(needed("salam ə") && needed("привет") && needed("🙂") && needed("printf(\"%s\")"));
    }

    #[test]
    fn a_clip_has_the_text_where_android_looks_for_it() {
        let data = clip("ə🙂");
        let mut r = ParcelReader::new(&data);
        assert_eq!((r.i32(), r.char_sequence()), (Ok(1), Ok(None)));
        assert_eq!((r.i32(), r.str16()), (Ok(1), Ok(Some("text/plain".into()))));
        assert_eq!((r.i32(), r.i64()), (Ok(-1), Ok(0)));
        assert_eq!([r.i32(), r.i32(), r.i32(), r.i32(), r.i32()], [Ok(0), Ok(1), Ok(0), Ok(0), Ok(1)]);
        assert_eq!((r.char_sequence(), r.str8()), (Ok(Some("ə🙂".into())), Ok(None)));
        assert_eq!(r.rest(), [0; 16]);
    }
}
