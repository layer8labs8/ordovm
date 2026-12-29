//! The licences of everything that is inside the programs, as a text file that is installed
//! with them. A library under terms that do not fit both licences of OrdoVM is an error.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The programs, and the system that each is built for.
const PROGRAMS: [(&str, &[&str]); 2] = [
    ("x86_64-pc-windows-gnu", &["ordovm-gui", "ordovm-cli"]),
    ("x86_64-unknown-linux-musl", &["ordovm-guestd"]),
];

/// Licences that ask for no more than a notice, the preferred ones first, and how the names of
/// their files are told apart.
const FITTING: [(&str, &str); 11] = [
    ("MIT", "MIT"),
    ("Apache-2.0", "APACHE"),
    ("BSD-2-Clause", "BSD"),
    ("BSD-3-Clause", "BSD"),
    ("ISC", "ISC"),
    ("Zlib", "ZLIB"),
    ("BSL-1.0", "BOOST"),
    ("Unicode-3.0", "UNICODE"),
    ("0BSD", "0BSD"),
    ("CC0-1.0", "CC0"),
    ("Unlicense", "UNLICENSE"),
];

/// For libraries that come without the text of their licence. These texts name no author.
const STANDARD_TEXTS: [(&str, &str); 3] = [
    ("Apache-2.0", include_str!("../../../licenses/Apache-2.0.txt")),
    ("BSL-1.0", include_str!("../../../licenses/BSL-1.0.txt")),
    ("CC0-1.0", "Given to the public domain by its author: https://creativecommons.org/publicdomain/zero/1.0/"),
];

/// What the compiler adds, and what OrdoVM follows closely.
const OTHER_PARTS: [(&str, &str); 4] = [
    ("The C runtime of the Windows programs: MinGW-w64", include_str!("../../../licenses/mingw-w64-runtime.txt")),
    ("Threads of the C runtime of the Windows programs: winpthreads", include_str!("../../../licenses/winpthreads.txt")),
    ("The C library of ordovm-guestd: musl", include_str!("../../../licenses/musl.txt")),
    (
        "Names, numbers and structures that the graphics card shares with its driver: virgl_hw.h of Mesa",
        include_str!("../../../licenses/mesa-virgl.txt"),
    ),
];

const LINE: &str = "================================================================================";

struct Library {
    name: String,
    version: String,
    licence: String,
    repository: String,
    folder: PathBuf,
}

/// The whole file, for the sources in the folder `workspace`.
pub fn text(workspace: &Path) -> Result<String, String> {
    let mut libraries = BTreeMap::new();
    for (target, programs) in PROGRAMS {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let json = output(
            Command::new(cargo)
                .args(["metadata", "--locked", "--format-version=1", "--filter-platform", target])
                .current_dir(workspace),
        )?;
        let metadata = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        for library in inside(&metadata, programs)? {
            libraries.insert((library.name.clone(), library.version.clone()), library);
        }
    }
    let libraries: Vec<Library> = libraries.into_values().collect();

    let mut out = String::from(
        "OrdoVM contains the work of many other people. This file names it and holds its licences.\n\n\
         OrdoVM itself is under the GNU Affero General Public License, version 3 (LICENSE.txt), or under a\n\
         commercial license: layer8labs8@gmail.com. The Linux kernel next to it is a program of its own, under the\n\
         GNU General Public License, version 2 (KERNEL.txt). Neither changes the licences below.\n\n\
         The source of OrdoVM: https://github.com/layer8labs8/ordovm\n\n\
         The systems that run in the machines come from their own publishers and are not part of OrdoVM.\n\n",
    );
    out += &format!("{LINE}\nLibraries\n{LINE}\n\n");
    for l in &libraries {
        out += &format!("{} {}  {}  {}\n", l.name, l.version, l.licence, l.repository);
    }
    for (users, text) in texts(&libraries)? {
        out += &format!("\n{LINE}\n{}\n{LINE}\n\n{text}\n", wrapped(&users));
    }
    for (what, text) in OTHER_PARTS {
        out += &format!("\n{LINE}\n{what}\n{LINE}\n\n{}\n", tidy(text));
    }
    out += &format!("\n{LINE}\nThe standard library of Rust\n{LINE}\n\n{}\n", rust_library()?);
    Ok(out)
}

fn output(command: &mut Command) -> Result<String, String> {
    let out = command.output().map_err(|e| format!("{command:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{command:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

/// The libraries of others that `programs` are made with. Tools for building and testing do not
/// get into them.
fn inside(metadata: &Value, programs: &[&str]) -> Result<Vec<Library>, String> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let string = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let packages: HashMap<String, Value> =
        list(&metadata["packages"]).into_iter().map(|p| (string(&p["id"]), p)).collect();
    let nodes: HashMap<String, Value> =
        list(&metadata["resolve"]["nodes"]).into_iter().map(|n| (string(&n["id"]), n)).collect();

    let mut open: Vec<String> = Vec::new();
    for program in programs {
        let found = packages.iter().find(|(_, p)| p["name"] == *program && p["source"].is_null());
        open.push(found.ok_or_else(|| format!("there is no {program}"))?.0.clone());
    }
    let mut seen = BTreeSet::new();
    while let Some(id) = open.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        for dep in list(&nodes[&id]["deps"]) {
            if list(&dep["dep_kinds"]).iter().any(|k| k["kind"].is_null()) {
                open.push(string(&dep["pkg"]));
            }
        }
    }

    let ours = |p: &Value| p["source"].is_null() && string(&p["name"]).starts_with("ordovm-");
    let library = |p: &Value| Library {
        name: string(&p["name"]),
        version: string(&p["version"]),
        licence: string(&p["license"]),
        repository: string(&p["repository"]),
        folder: Path::new(p["manifest_path"].as_str().unwrap_or_default()).parent().unwrap_or(Path::new("")).into(),
    };
    Ok(seen.iter().map(|id| &packages[id]).filter(|p| !ours(p)).map(library).collect())
}

/// Every text once, with the libraries that it belongs to.
fn texts(libraries: &[Library]) -> Result<Vec<(Vec<String>, String)>, String> {
    let mut texts: Vec<(Vec<String>, String)> = Vec::new();
    let mut known: HashMap<String, usize> = HashMap::new();
    for library in libraries {
        let name = format!("{} {}", library.name, library.version);
        for text in texts_of(library, libraries).map_err(|e| format!("{name}: {e}"))? {
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let at = *known.entry(words).or_insert_with(|| {
                texts.push((Vec::new(), text));
                texts.len() - 1
            });
            if !texts[at].0.contains(&name) {
                texts[at].0.push(name.clone());
            }
        }
    }
    Ok(texts)
}

fn texts_of(library: &Library, all: &[Library]) -> Result<Vec<String>, String> {
    let chosen = choose(&library.licence, &FITTING.map(|(id, _)| id))
        .ok_or_else(|| format!("the licence `{}` is not known to fit OrdoVM", library.licence))?;
    let own = licence_files(&library.folder, &chosen)?;
    if !own.is_empty() {
        return Ok(own);
    }
    // Several libraries of one project: often only one of them has the text.
    let same_project = |l: &&Library| l.repository == library.repository && l.licence == library.licence;
    if !library.repository.is_empty() {
        for other in all.iter().filter(same_project) {
            let theirs = licence_files(&other.folder, &chosen)?;
            if !theirs.is_empty() {
                return Ok(theirs);
            }
        }
    }
    let standard = choose(&library.licence, &STANDARD_TEXTS.map(|(id, _)| id))
        .ok_or_else(|| format!("the text of its licence `{}` is missing", library.licence))?;
    Ok(STANDARD_TEXTS.iter().filter(|(id, _)| standard.contains(&id.to_string())).map(|(_, t)| tidy(t)).collect())
}

/// The files in `folder` with the terms of the `chosen` licences, and all other notices.
fn licence_files(folder: &Path, chosen: &[String]) -> Result<Vec<String>, String> {
    let mut files: Vec<(String, PathBuf)> = fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .flatten()
        .filter(|f| f.path().is_file())
        .map(|f| (f.file_name().to_string_lossy().to_uppercase(), f.path()))
        .collect();
    files.sort();
    let starts = |name: &str, with: &[&str]| with.iter().any(|w| name.starts_with(w));
    let (notices, terms): (Vec<_>, Vec<_>) = files
        .into_iter()
        .filter(|(name, _)| starts(name, &["LICEN", "UNLICEN", "COPYING", "COPYRIGHT", "NOTICE", "PATENT"]))
        .partition(|(name, _)| starts(name, &["COPYRIGHT", "NOTICE", "PATENT"]));

    let mark = |id: &str| FITTING.iter().find(|(known, _)| *known == id).map_or("", |(_, mark)| mark);
    let marked = |name: &str| FITTING.iter().any(|(_, mark)| name.contains(mark));
    let mut wanted = BTreeSet::new();
    for id in chosen {
        let exact: Vec<_> = terms.iter().filter(|(name, _)| name.contains(mark(id))).collect();
        let general: Vec<_> = terms.iter().filter(|(name, _)| !marked(name)).collect();
        let take = [exact, general, terms.iter().collect()].into_iter().find(|files| !files.is_empty());
        wanted.extend(take.unwrap_or_default().into_iter().map(|(_, path)| path.clone()));
    }
    wanted.extend(notices.into_iter().map(|(_, path)| path));
    let read = |path: &PathBuf| fs::read(path).map(|b| tidy(&String::from_utf8_lossy(&b))).map_err(|e| e.to_string());
    wanted.iter().map(read).collect()
}

/// Of a licence such as `(MIT OR Apache-2.0) AND Unicode-3.0`, the parts to go by if only those
/// in `fitting` will do. The first of them are preferred.
fn choose(licence: &str, fitting: &[&str]) -> Option<Vec<String>> {
    fn either(words: &mut std::iter::Peekable<std::vec::IntoIter<String>>, fitting: &[&str]) -> Option<Vec<String>> {
        let mut options = vec![all(words, fitting)];
        while words.next_if(|w| w == "OR").is_some() {
            options.push(all(words, fitting));
        }
        let worst = |ids: &Vec<String>| ids.iter().filter_map(|id| fitting.iter().position(|f| f == id)).max();
        options.into_iter().flatten().min_by_key(worst)
    }
    fn all(words: &mut std::iter::Peekable<std::vec::IntoIter<String>>, fitting: &[&str]) -> Option<Vec<String>> {
        let mut parts = one(words, fitting);
        while words.next_if(|w| w == "AND").is_some() {
            let more = one(words, fitting);
            parts = parts.zip(more).map(|(a, b)| [a, b].concat());
        }
        parts
    }
    fn one(words: &mut std::iter::Peekable<std::vec::IntoIter<String>>, fitting: &[&str]) -> Option<Vec<String>> {
        let word = words.next()?;
        if word == "(" {
            let inner = either(words, fitting);
            words.next_if(|w| w == ")")?;
            return inner;
        }
        fitting.contains(&word.as_str()).then(|| vec![word])
    }
    let spaced = licence.replace('/', " OR ").replace('(', " ( ").replace(')', " ) ");
    let words: Vec<String> = spaced.split_whitespace().map(String::from).collect();
    let mut words = words.into_iter().peekable();
    let chosen = either(&mut words, fitting)?;
    words.next().is_none().then_some(chosen)
}

/// What Rust says about its library, which is in every program.
fn rust_library() -> Result<String, String> {
    let sysroot = output(Command::new("rustc").args(["--print", "sysroot"]))?;
    let page = Path::new(sysroot.trim()).join("share/doc/rust/COPYRIGHT-library.html");
    let html = fs::read_to_string(&page)
        .map_err(|e| format!("{}: {e}; `rustup component add rust-docs` brings it", page.display()))?;
    Ok(plain(&html))
}

/// The words of a page. A long text that comes again is only there the first time.
fn plain(html: &str) -> String {
    let body = html.split_once("<body>").map_or(html, |(_, body)| body);
    let mut seen: Vec<&str> = Vec::new();
    let mut kept = String::new();
    for (i, part) in body.split("<pre>").enumerate() {
        let (text, rest) = if i == 0 { ("", part) } else { part.split_once("</pre>").unwrap_or((part, "")) };
        if let Some(n) = seen.iter().position(|t| !t.is_empty() && *t == text) {
            kept += &format!("(text {n} above)\n");
        } else if i > 0 {
            kept += &format!("(text {})\n{text}\n", seen.len());
            seen.push(text);
        }
        kept += rest;
    }
    let mut words = String::new();
    for (i, part) in kept.split('<').enumerate() {
        words += if i == 0 { part } else { part.split_once('>').map_or("", |(_, after)| after) };
    }
    tidy(&letters(&words))
}

/// With the letters that a page has to write as `&lt;` or `&#60;`.
fn letters(text: &str) -> String {
    let mut parts = text.split('&');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let known = part.split_once(';').and_then(|(code, rest)| {
            let letter = match code {
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "amp" => '&',
                _ => {
                    let number = code.strip_prefix('#')?;
                    let hex = number.strip_prefix('x').map(|n| u32::from_str_radix(n, 16));
                    char::from_u32(hex.unwrap_or_else(|| number.parse()).ok()?)?
                }
            };
            Some((letter, rest))
        });
        match known {
            Some((letter, rest)) => {
                out.push(letter);
                out += rest;
            }
            None => out = out + "&" + part,
        }
    }
    out
}

/// Without spaces at the ends of lines, and never more than one empty line.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut empty = true;
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim_end) {
        if line.is_empty() && empty {
            continue;
        }
        empty = line.is_empty();
        out += line;
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn wrapped(names: &[String]) -> String {
    let mut out = String::new();
    let mut width = 0;
    for (i, name) in names.iter().enumerate() {
        let name = if i + 1 < names.len() { format!("{name}, ") } else { name.clone() };
        if width + name.len() > LINE.len() && width > 0 {
            out = format!("{}\n", out.trim_end());
            width = 0;
        }
        width += name.len();
        out += &name;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_simplest_licence_that_fits() {
        let choose = |licence| choose(licence, &FITTING.map(|(id, _)| id)).map(|ids| ids.join("+"));
        for (licence, chosen) in [
            ("MIT", Some("MIT")),
            ("Apache-2.0/MIT", Some("MIT")),
            ("Zlib OR Apache-2.0 OR MIT", Some("MIT")),
            ("Apache-2.0 OR GPL-2.0-only", Some("Apache-2.0")),
            ("(MIT OR Apache-2.0) AND Unicode-3.0", Some("MIT+Unicode-3.0")),
            ("Apache-2.0 AND MIT", Some("Apache-2.0+MIT")),
            ("GPL-3.0-only", None),
            ("MIT AND GPL-2.0-only", None),
            ("MIT AND (LGPL-2.1-only OR MPL-2.0)", None),
            ("", None),
        ] {
            assert_eq!(choose(licence).as_deref(), chosen, "{licence}");
        }
    }

    #[test]
    fn a_page_becomes_text_and_repeats_nothing() {
        let page = "<style>x</style><body>\n<h1>A &amp; B</h1>\n\n\n<pre>MIT &lt;c&gt;</pre> <p>C</p><pre>MIT &lt;c&gt;</pre>";
        assert_eq!(letters("&#60;a&#x27;&nbsp; & b&"), "<a'&nbsp; & b&");
        assert_eq!(plain(page), "A & B\n\n(text 0)\nMIT <c>\n C(text 0 above)");
    }

    /// Also finds a new library whose licence does not fit.
    #[test]
    fn every_library_has_its_licence() {
        let text = text(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))).unwrap();
        for part in ["\niced 0.14.", "\nserde 1.", "Rich Felker", "MinGW-w64 runtime", "Rust Project Developers", "Red Hat"] {
            assert!(text.contains(part), "{part}");
        }
        assert!(!text.contains("\nordovm-"));
    }
}
