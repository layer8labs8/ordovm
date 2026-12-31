//! Android `Parcel` wire format: the subset needed to call system services over binder and
//! to read `AccessibilityNodeInfo` (Android 12 layout).
//!
//! Kept free of I/O so it can be unit tested on any host.

use std::fmt;

/// `flat_binder_object.hdr.type` for an object owned by the sender / by another process.
pub const BINDER_TYPE_BINDER: u32 = 0x7362_2a85;
pub const BINDER_TYPE_HANDLE: u32 = 0x7368_2a85;
/// `'SYST'`: header `Parcel::writeInterfaceToken` puts in front of the interface name.
const INTERFACE_HEADER: i32 = 0x5359_5354;
const FLAT_OBJECT_LEN: usize = 24;
/// Upper bound for element counts, so a misread length cannot allocate wildly.
const MAX_COUNT: i32 = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParcelError {
    Truncated,
    /// The service threw; `code` is `Parcel.EX_*`.
    Exception { code: i32, message: String },
    Unsupported(String),
}

impl fmt::Display for ParcelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "parcel ended early"),
            Self::Exception { code, message } => write!(f, "service exception {code}: {message}"),
            Self::Unsupported(what) => write!(f, "unsupported parcel content: {what}"),
        }
    }
}

const fn pad4(len: usize) -> usize {
    (len + 3) & !3
}

/// Builds the data and object-offset buffers of a transaction.
#[derive(Debug, Default)]
pub struct ParcelWriter {
    pub data: Vec<u8>,
    pub objects: Vec<u64>,
}

impl ParcelWriter {
    /// A request to `interface` (`Parcel::writeInterfaceToken`).
    pub fn request(interface: &str) -> Self {
        let mut p = Self::default();
        p.i32(0); // strict mode policy
        p.i32(-1); // work source uid: unset
        p.i32(INTERFACE_HEADER);
        p.str16(Some(interface));
        p
    }

    pub fn i32(&mut self, v: i32) {
        self.data.extend_from_slice(&v.to_le_bytes());
    }

    pub fn i64(&mut self, v: i64) {
        self.data.extend_from_slice(&v.to_le_bytes());
    }

    pub fn str16(&mut self, s: Option<&str>) {
        let Some(s) = s else {
            self.i32(-1);
            return;
        };
        let units: Vec<u16> = s.encode_utf16().collect();
        self.i32(units.len() as i32);
        for u in units.iter().chain(std::iter::once(&0)) {
            self.data.extend_from_slice(&u.to_le_bytes());
        }
        self.data.resize(pad4(self.data.len()), 0);
    }

    pub fn str8(&mut self, s: Option<&str>) {
        let Some(s) = s else {
            self.i32(-1);
            return;
        };
        self.i32(s.len() as i32);
        self.data.extend_from_slice(s.as_bytes());
        self.data.push(0);
        self.data.resize(pad4(self.data.len()), 0);
    }

    /// A binder object owned by this process, identified by the non-zero `id`.
    pub fn local_binder(&mut self, id: u64, stability: i32) {
        self.objects.push(self.data.len() as u64);
        self.data.extend_from_slice(&BINDER_TYPE_BINDER.to_le_bytes());
        self.data.extend_from_slice(&0x17fu32.to_le_bytes()); // accepts fds, lowest priority
        self.data.extend_from_slice(&id.to_le_bytes());
        self.data.extend_from_slice(&id.to_le_bytes());
        self.i32(stability);
    }
}

/// A binder object received from another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteBinder {
    pub handle: u32,
    /// Stability word that followed the object; our own objects must be sent with it too.
    pub stability: i32,
}

pub struct ParcelReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ParcelReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Consume `len` bytes plus padding, returning the unpadded bytes.
    fn take(&mut self, len: usize) -> Result<&'a [u8], ParcelError> {
        let end = self.pos.checked_add(len).ok_or(ParcelError::Truncated)?;
        let bytes = self.data.get(self.pos..end).ok_or(ParcelError::Truncated)?;
        self.pos = pad4(end).min(self.data.len());
        Ok(bytes)
    }

    /// Everything that was not read yet.
    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub fn i32(&mut self) -> Result<i32, ParcelError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub fn i64(&mut self) -> Result<i64, ParcelError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn skip_words(&mut self, words: usize) -> Result<(), ParcelError> {
        self.take(words * 4).map(|_| ())
    }

    fn count(&mut self) -> Result<usize, ParcelError> {
        match self.i32()? {
            n if n <= 0 => Ok(0),
            n if n > MAX_COUNT => Err(ParcelError::Unsupported(format!("list of {n} items"))),
            n => Ok(n as usize),
        }
    }

    pub fn str16(&mut self) -> Result<Option<String>, ParcelError> {
        let len = self.i32()?;
        if len < 0 {
            return Ok(None);
        }
        let bytes = self.take((len as usize + 1).checked_mul(2).ok_or(ParcelError::Truncated)?)?;
        let units: Vec<u16> = bytes[..len as usize * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    pub fn str8(&mut self) -> Result<Option<String>, ParcelError> {
        let len = self.i32()?;
        if len < 0 {
            return Ok(None);
        }
        let bytes = self.take(len as usize + 1)?;
        Ok(Some(String::from_utf8_lossy(&bytes[..len as usize]).into_owned()))
    }

    /// Skip the interface token at the start of an incoming request.
    pub fn skip_interface_token(&mut self) -> Result<(), ParcelError> {
        self.skip_words(3)?;
        self.str16().map(|_| ())
    }

    /// Read the exception header of a reply.
    pub fn exception(&mut self) -> Result<(), ParcelError> {
        const EX_HAS_STRICTMODE_REPLY_HEADER: i32 = -128;
        match self.i32()? {
            0 => Ok(()),
            EX_HAS_STRICTMODE_REPLY_HEADER => {
                let start = self.pos;
                let size = self.i32()?.max(4) as usize;
                self.pos = start;
                self.take(size).map(|_| ())
            }
            code => Err(ParcelError::Exception {
                code,
                message: self.str16().ok().flatten().unwrap_or_default(),
            }),
        }
    }

    pub fn binder(&mut self) -> Result<Option<RemoteBinder>, ParcelError> {
        let obj = self.take(FLAT_OBJECT_LEN)?;
        let stability = self.i32()?;
        let kind = u32::from_le_bytes(obj[0..4].try_into().unwrap());
        let handle = u32::from_le_bytes(obj[8..12].try_into().unwrap());
        Ok((kind == BINDER_TYPE_HANDLE).then_some(RemoteBinder { handle, stability }))
    }

    fn skip_bundle(&mut self) -> Result<(), ParcelError> {
        match self.i32()? {
            len if len <= 0 => Ok(()),
            len => self.take(4 + len as usize).map(|_| ()), // magic + contents
        }
    }

    /// `TextUtils.CHAR_SEQUENCE_CREATOR`: plain text, or styled text whose spans are dropped.
    pub fn char_sequence(&mut self) -> Result<Option<String>, ParcelError> {
        let plain = self.i32()? != 0;
        let text = self.str8()?;
        if plain || text.is_none() {
            return Ok(text);
        }
        loop {
            match self.i32()? {
                0 => return Ok(text),
                2 | 3 | 4 | 7 | 12 | 20 | 21 | 25 | 27 | 28 => self.skip_words(1)?,
                5 | 6 | 14 | 15 => {}
                10 | 16 => self.skip_words(2)?,
                9 => self.skip_words(3)?,
                8 => self.skip_words(4)?,
                1 | 11 => {
                    self.str16()?;
                }
                13 => {
                    self.str16()?;
                    self.skip_words(2)?;
                }
                18 => {
                    self.str16()?;
                    self.str16()?;
                }
                24 => {
                    self.str16()?;
                    self.skip_bundle()?;
                }
                26 => {
                    self.str16()?;
                    self.skip_words(1)?;
                }
                29 => {
                    self.char_sequence()?;
                }
                other => return Err(ParcelError::Unsupported(format!("text span type {other}"))),
            }
            self.skip_words(3)?; // start, end, flags
        }
    }
}

/// `AccessibilityNodeInfo.BOOLEAN_PROPERTY_*` bits.
pub mod prop {
    pub const CHECKABLE: i32 = 1;
    pub const CHECKED: i32 = 1 << 1;
    pub const FOCUSABLE: i32 = 1 << 2;
    pub const FOCUSED: i32 = 1 << 3;
    pub const SELECTED: i32 = 1 << 4;
    pub const CLICKABLE: i32 = 1 << 5;
    pub const LONG_CLICKABLE: i32 = 1 << 6;
    pub const ENABLED: i32 = 1 << 7;
    pub const PASSWORD: i32 = 1 << 8;
    pub const SCROLLABLE: i32 = 1 << 9;
    pub const VISIBLE_TO_USER: i32 = 1 << 11;
}

/// The parts of an `AccessibilityNodeInfo` a UI dump needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeInfo {
    pub id: i64,
    pub children: Vec<i64>,
    /// `[left, top, right, bottom]` in screen pixels.
    pub bounds: [i32; 4],
    pub props: i32,
    pub package: String,
    pub class: String,
    pub text: String,
    pub desc: String,
    pub resource_id: String,
}

impl NodeInfo {
    pub fn has(&self, bit: i32) -> bool {
        self.props & bit != 0
    }

    /// Mirror of `AccessibilityNodeInfo.initFromParcel` (Android 12): a 64-bit mask of the
    /// fields that differ from their default, then those fields in order.
    pub fn read(p: &mut ParcelReader<'_>) -> Result<Self, ParcelError> {
        let mask = p.i64()? as u64;
        let has = |bit: u32| mask & (1 << bit) != 0;
        let mut node = NodeInfo::default();
        let words = |p: &mut ParcelReader<'_>, bit: u32, n: usize| {
            if mask & (1 << bit) != 0 { p.skip_words(n) } else { Ok(()) }
        };
        let text = |p: &mut ParcelReader<'_>, bit: u32| {
            if mask & (1 << bit) != 0 {
                p.char_sequence().map(Option::unwrap_or_default)
            } else {
                Ok(String::new())
            }
        };

        words(p, 0, 1)?; // sealed
        if has(1) {
            node.id = p.i64()?;
        }
        words(p, 2, 1)?; // window id
        for bit in 3..=7 {
            words(p, bit, 2)?; // parent, label for, labeled by, traversal before/after
        }
        words(p, 8, 1)?; // connection id
        if has(9) {
            for _ in 0..p.count()? {
                node.children.push(p.i64()?);
            }
        }
        words(p, 10, 4)?; // bounds in parent
        if has(11) {
            let (top, bottom, left, right) = (p.i32()?, p.i32()?, p.i32()?, p.i32()?);
            node.bounds = [left, top, right, bottom];
        }
        if has(12) {
            p.i64()?; // standard actions
            for _ in 0..p.count()? {
                p.i32()?;
                p.char_sequence()?;
            }
        }
        words(p, 13, 1)?; // max text length
        words(p, 14, 1)?; // movement granularities
        if has(15) {
            node.props = p.i32()?;
        }
        node.package = text(p, 16)?;
        node.class = text(p, 17)?;
        node.text = text(p, 18)?;
        let hint = text(p, 19)?;
        text(p, 20)?; // error
        text(p, 21)?; // state description
        node.desc = text(p, 22)?;
        text(p, 23)?; // pane title
        text(p, 24)?; // tooltip
        if has(25) {
            node.resource_id = p.str16()?.unwrap_or_default();
        }
        for bit in 26..=30 {
            words(p, bit, 1)?; // selection start/end, input type, live region, drawing order
        }
        if has(31) {
            for _ in 0..p.count()? {
                p.str16()?;
            }
        }
        if has(32) {
            p.skip_bundle()?;
        }
        words(p, 33, 4)?; // range info
        words(p, 34, 4)?; // collection info
        words(p, 35, 6)?; // collection item info
        if has(36) {
            for _ in 0..p.count()? {
                let region = p.count()?;
                p.take(region)?;
                p.i64()?;
            }
        }
        if has(37) {
            return Err(ParcelError::Unsupported("extra rendering info".into()));
        }
        if has(38) {
            p.binder()?;
        }
        if has(39) {
            p.binder()?;
        }
        words(p, 40, 2)?; // leashed parent node id
        if node.text.is_empty() {
            node.text = hint;
        }
        Ok(node)
    }

    /// An optional node (`writeTypedObject`).
    pub fn read_optional(p: &mut ParcelReader<'_>) -> Result<Option<Self>, ParcelError> {
        if p.i32()? == 0 { Ok(None) } else { Self::read(p).map(Some) }
    }

    /// A list of nodes (`writeTypedList`).
    pub fn read_list(p: &mut ParcelReader<'_>) -> Result<Vec<Self>, ParcelError> {
        let mut out = Vec::new();
        for _ in 0..p.count()? {
            out.extend(Self::read_optional(p)?);
        }
        Ok(out)
    }
}

fn push_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
}

/// Part of `[left, top, right, bottom]` inside the area; all zero when there is none.
fn clip([l, t, r, b]: [i32; 4], width: i32, height: i32) -> [i32; 4] {
    let (l, t, r, b) = (l.max(0), t.max(0), r.min(width), b.min(height));
    if l < r && t < b { [l, t, r, b] } else { [0; 4] }
}

/// Write the tree below `root` in the format of `uiautomator dump`: invisible subtrees are
/// left out and bounds are clipped to the `width` x `height` area.
pub fn nodes_to_xml(
    root: i64,
    nodes: &std::collections::HashMap<i64, NodeInfo>,
    rotation: i32,
    width: i32,
    height: i32,
) -> String {
    enum Step {
        Open(i64, usize),
        Close,
    }
    let mut out = format!(
        "<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"{rotation}\">"
    );
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![Step::Open(root, 0)];
    while let Some(step) = stack.pop() {
        let Step::Open(id, index) = step else {
            out.push_str("</node>");
            continue;
        };
        let Some(node) = nodes.get(&id) else { continue };
        if !node.has(prop::VISIBLE_TO_USER) || !seen.insert(id) {
            continue;
        }
        out.push_str(&format!("<node index=\"{index}\""));
        for (key, value) in [
            ("text", &node.text),
            ("resource-id", &node.resource_id),
            ("class", &node.class),
            ("package", &node.package),
            ("content-desc", &node.desc),
        ] {
            out.push_str(&format!(" {key}=\""));
            push_escaped(&mut out, value);
            out.push('"');
        }
        for (key, bit) in [
            ("checkable", prop::CHECKABLE),
            ("checked", prop::CHECKED),
            ("clickable", prop::CLICKABLE),
            ("enabled", prop::ENABLED),
            ("focusable", prop::FOCUSABLE),
            ("focused", prop::FOCUSED),
            ("scrollable", prop::SCROLLABLE),
            ("long-clickable", prop::LONG_CLICKABLE),
            ("password", prop::PASSWORD),
            ("selected", prop::SELECTED),
        ] {
            out.push_str(&format!(" {key}=\"{}\"", node.has(bit)));
        }
        let [l, t, r, b] = clip(node.bounds, width, height);
        out.push_str(&format!(" bounds=\"[{l},{t}][{r},{b}]\">"));
        stack.push(Step::Close);
        for (i, child) in node.children.iter().enumerate().rev() {
            stack.push(Step::Open(*child, i));
        }
    }
    out.push_str("</hierarchy>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn request_header_and_strings_match_the_wire_format() {
        let mut p = ParcelWriter::request("ab");
        p.str16(None);
        #[rustfmt::skip]
        let want = [
            0, 0, 0, 0,  0xff, 0xff, 0xff, 0xff,  b'T', b'S', b'Y', b'S',
            2, 0, 0, 0,  b'a', 0, b'b', 0,  0, 0, 0, 0,
            0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(p.data, want);
        let mut r = ParcelReader::new(&p.data);
        r.skip_interface_token().unwrap();
        assert_eq!(r.str16().unwrap(), None);
        assert_eq!(r.i32(), Err(ParcelError::Truncated));
    }

    #[test]
    fn exceptions_carry_code_and_message() {
        let mut p = ParcelWriter::default();
        p.i32(-5);
        p.str16(Some("already registered"));
        assert_eq!(
            ParcelReader::new(&p.data).exception(),
            Err(ParcelError::Exception { code: -5, message: "already registered".into() })
        );
        let mut p = ParcelWriter::default();
        p.i32(-128);
        p.i32(8);
        p.i32(0);
        p.i32(42);
        let mut r = ParcelReader::new(&p.data);
        r.exception().unwrap();
        assert_eq!(r.i32(), Ok(42));
    }

    fn write_node(p: &mut ParcelWriter, id: i64, children: &[i64], text: &str, styled: bool) {
        let mask: i64 = (1 << 1) | (1 << 9) | (1 << 11) | (1 << 12) | (1 << 15) | (1 << 18) | (1 << 25) | (1 << 32);
        p.i64(mask);
        p.i64(id);
        p.i32(children.len() as i32);
        children.iter().for_each(|c| p.i64(*c));
        [20, 60, -10, 110].iter().for_each(|v| p.i32(*v)); // top, bottom, left, right
        p.i64(0x10);
        p.i32(1); // one custom action
        p.i32(16908342);
        p.i32(1);
        p.str8(Some("Show"));
        p.i32(prop::VISIBLE_TO_USER | prop::CLICKABLE | prop::ENABLED);
        p.i32(if styled { 0 } else { 1 });
        p.str8(Some(text));
        if styled {
            for v in [2, 0xff00, 0, 3, 33, 5, 0, 1, 33, 0] {
                p.i32(v); // color span, strikethrough span, end
            }
        }
        p.str16(Some("com.app:id/ok"));
        p.i32(4); // bundle: length, magic, contents
        p.i32(0x4c44_4e42);
        p.i32(7);
    }

    #[test]
    fn reads_node_lists_with_styled_text_and_extras() {
        let mut p = ParcelWriter::default();
        p.i32(3);
        p.i32(1);
        write_node(&mut p, 1, &[2], "A & \"B\"", true);
        p.i32(0); // null element
        p.i32(1);
        write_node(&mut p, 2, &[], "ünïcode", false);
        let nodes = NodeInfo::read_list(&mut ParcelReader::new(&p.data)).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].bounds, [-10, 20, 110, 60]);
        assert_eq!((nodes[0].text.as_str(), nodes[1].text.as_str()), ("A & \"B\"", "ünïcode"));
        assert_eq!(nodes[1].resource_id, "com.app:id/ok");

        // Every truncation fails cleanly.
        for cut in 0..p.data.len() {
            let _ = NodeInfo::read_list(&mut ParcelReader::new(&p.data[..cut]));
        }

        let map: HashMap<i64, NodeInfo> = nodes.into_iter().map(|n| (n.id, n)).collect();
        let xml = nodes_to_xml(1, &map, 1, 100, 200);
        assert!(xml.contains("<hierarchy rotation=\"1\"><node index=\"0\" text=\"A &amp; &quot;B&quot;\""));
        assert!(xml.contains("bounds=\"[0,20][100,60]\""));
        assert!(xml.ends_with("</node></node></hierarchy>"));
    }

    #[test]
    fn unknown_spans_are_reported() {
        let mut p = ParcelWriter::default();
        p.i32(0);
        p.str8(Some("x"));
        p.i32(17);
        assert!(matches!(
            ParcelReader::new(&p.data).char_sequence(),
            Err(ParcelError::Unsupported(_))
        ));
    }

    #[test]
    fn bounds_outside_the_area_become_empty() {
        assert_eq!(clip([48, 1207, 144, 1271], 720, 1184), [0; 4]);
        assert_eq!(clip([0, 1100, 720, 1250], 720, 1184), [0, 1100, 720, 1184]);
    }

    #[test]
    fn invisible_subtrees_and_cycles_are_left_out() {
        let node = |id, children: &[i64], props| NodeInfo {
            id,
            children: children.to_vec(),
            props,
            ..Default::default()
        };
        let map = HashMap::from([
            (1, node(1, &[2, 3, 1], prop::VISIBLE_TO_USER)),
            (2, node(2, &[], 0)),
            (3, node(3, &[], prop::VISIBLE_TO_USER)),
        ]);
        let xml = nodes_to_xml(1, &map, 0, 10, 10);
        assert_eq!(xml.matches("<node ").count(), 2);
        assert!(xml.contains("<node index=\"1\""));
    }
}
