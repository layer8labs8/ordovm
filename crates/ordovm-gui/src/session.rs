//! What the desktop inside a VM is asked to do: take the size of its window, and share what
//! somebody has copied. `ordovm-desktop` (see `setup.sh`) runs a program in its session.

use ordovm_ai::{AgentRuntime, AiError, RemoteHttpRuntime};

/// More copied text than this stays where it is.
const MAX_COPIED: usize = 2_000_000;
/// Linux takes arguments of up to 128 KiB, and quotes in the text become longer on the way.
const PIECE: usize = 30_000;

/// A desktop is not usable any smaller, and larger pictures are too much for the processor.
const SMALLEST: (u32, u32) = (640, 400);
const LARGEST: (u32, u32) = (3840, 2160);

/// `$1` x `$2`: any size can be had, as nothing but memory shows the picture. The sizes of
/// earlier windows are forgotten.
const RESIZE: &str = r#"
size=ordovm-$1x$2
xrandr --newmode $size $(($1 * $2 * 60 / 1000000 + 1)) $1 $(($1 + 8)) $(($1 + 16)) $(($1 + 24)) \
    $2 $(($2 + 1)) $(($2 + 2)) $(($2 + 3)) 2>/dev/null
xrandr --addmode Virtual-1 $size && xrandr --output Virtual-1 --mode $size || exit
for old in $(xrandr | grep -o '^ *ordovm-[0-9x]*'); do
    [ $old = $size ] || { xrandr --delmode Virtual-1 $old; xrandr --rmmode $old; }
done"#;

/// `$1` is the next piece of the text.
const ADD_PIECE: &str = r#"printf %s "$1" >> "$XDG_RUNTIME_DIR/ordovm-copied""#;
/// `xclip` stays and answers those who paste.
const COPY_PIECES: &str = r#"cd "$XDG_RUNTIME_DIR" && touch ordovm-copied && mv ordovm-copied ordovm-copy &&
xclip -selection clipboard -i ordovm-copy >/dev/null 2>&1; status=$?; rm -f ordovm-copy; exit $status"#;

/// Copied text without the line ends of Windows, or `None` if there is none to share.
pub fn to_share(text: &str) -> Option<String> {
    (!text.is_empty() && text.len() <= MAX_COPIED && !text.contains('\0')).then(|| text.replace("\r\n", "\n"))
}

/// The same for the clipboard of this computer.
pub fn for_this_computer(text: &str) -> String {
    if cfg!(windows) { text.replace('\n', "\r\n") } else { text.into() }
}

/// The nearest size that a desktop can have.
pub fn possible_size((width, height): (u32, u32)) -> (u32, u32) {
    (width.clamp(SMALLEST.0, LARGEST.0), height.clamp(SMALLEST.1, LARGEST.1))
}

fn run(runtime: &mut dyn AgentRuntime, script: &str, args: &[&str]) -> Result<String, AiError> {
    let args = ["sh", "-c", script, "sh"].iter().chain(args).map(|a| a.to_string()).collect::<Vec<_>>();
    match runtime.exec("ordovm-desktop", &args, 5_000)? {
        (0, output, _) => Ok(output),
        (code, _, error) => Err(AiError::Guest(format!("exit code {code}: {}", error.trim()))),
    }
}

/// Fails while the desktop is still starting.
pub fn resize(runtime: &mut RemoteHttpRuntime, (width, height): (u32, u32)) -> Result<(), AiError> {
    run(runtime, RESIZE, &[&width.to_string(), &height.to_string()]).map(drop)
}

/// Text cut into pieces of at most `size` bytes.
fn pieces(mut text: &str, size: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    while !text.is_empty() {
        let end = (0..=size.min(text.len())).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        let (piece, rest) = text.split_at(end);
        pieces.push(piece);
        text = rest;
    }
    pieces
}

/// Copy `text` inside.
pub fn copy_in(runtime: &mut RemoteHttpRuntime, text: &str) -> Result<(), AiError> {
    run(runtime, r#"rm -f "$XDG_RUNTIME_DIR/ordovm-copied""#, &[])?;
    for piece in pieces(text, PIECE) {
        run(runtime, ADD_PIECE, &[piece])?;
    }
    run(runtime, COPY_PIECES, &[]).map(drop)
}

/// The text that was copied inside.
pub fn copied(runtime: &mut RemoteHttpRuntime) -> Result<Option<String>, AiError> {
    let script = format!("timeout 2 xclip -selection clipboard -t UTF8_STRING -o | head -c {}", MAX_COPIED + 1);
    run(runtime, &script, &[]).map(|text| to_share(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_text_is_cut_between_letters_and_has_the_line_ends_of_its_system() {
        assert_eq!(pieces("əəə", 3), ["ə", "ə", "ə"]);
        assert_eq!(pieces("abcde", 2), ["ab", "cd", "e"]);
        assert!(pieces("", 2).is_empty());
        assert_eq!(to_share("a\r\nb\n").as_deref(), Some("a\nb\n"));
        assert_eq!((to_share(""), to_share("a\0b"), to_share(&"x".repeat(MAX_COPIED + 1))), (None, None, None));
        assert_eq!(for_this_computer("a\nb"), if cfg!(windows) { "a\r\nb" } else { "a\nb" });
        assert_eq!(possible_size((100, 5000)), (640, 2160));
    }
}
