//! UI hierarchy dumps without `uiautomator`.
//!
//! `uiautomator dump` starts a Java process and always waits a full second for the screen to
//! settle, about two seconds per dump. This does the same work over binder: register as a UI
//! test automation client, fetch the active window's accessibility nodes, write them in the
//! same XML format.
//!
//! The transaction codes and layouts are those of Android 12 (API 31); on anything else the
//! caller falls back to `uiautomator`.

use crate::binder::Binder;
use crate::parcel::{NodeInfo, ParcelError, ParcelReader, ParcelWriter, RemoteBinder, nodes_to_xml};
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const API_LEVEL: &str = "31";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const DUMP_TIMEOUT: Duration = Duration::from_secs(8);
const ROOT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_NODES: usize = 5000;

// Ids of our own binder objects.
const OBJ_OWNER: u64 = 1;
const OBJ_CLIENT: u64 = 2;
const OBJ_CALLBACK: u64 = 3;

// IAccessibilityManager
const REGISTER_UI_TEST_AUTOMATION: u32 = 10;
const UNREGISTER_UI_TEST_AUTOMATION: u32 = 11;
// IAccessibilityServiceClient
const CLIENT_INIT: u32 = 1;
// IAccessibilityServiceConnection
const FIND_NODE_BY_ID: u32 = 2;
// IAccessibilityInteractionConnectionCallback
const RESULT_NODE: u32 = 1;
const RESULT_NODES: u32 = 2;
const RESULT_PREFETCH: u32 = 3;
// IWindowManager
const GET_DEFAULT_DISPLAY_ROTATION: u32 = 45;
// IDisplayManager
const GET_DISPLAY_INFO: u32 = 1;

const ACTIVE_WINDOW_ID: i32 = i32::MAX;
/// `makeNodeId(ROOT_ITEM_ID, HOST_VIEW_ID)`: virtual descendant -1 above view `MAX - 1`.
const ROOT_NODE_ID: i64 = ((-1i64) << 32) | (i32::MAX - 1) as i64;
const FLAG_PREFETCH_DESCENDANTS: i32 = 4;

fn parcel_error(e: ParcelError) -> io::Error {
    io::Error::other(e.to_string())
}

/// `appWidth` and `appHeight` of a `getDisplayInfo` reply.
fn parse_app_area(reply: &[u8]) -> Result<(i32, i32), ParcelError> {
    let mut r = ParcelReader::new(reply);
    r.exception()?;
    if r.i32()? == 0 {
        return Err(ParcelError::Unsupported("no default display".into()));
    }
    for _ in 0..5 {
        r.i32()?; // layer stack, flags, type, display id, display group
    }
    match r.str16()?.as_deref() {
        None => {}
        Some("android.view.DisplayAddress$Physical") => {
            r.i64()?;
        }
        Some(other) => return Err(ParcelError::Unsupported(other.into())),
    }
    if let Some(info) = r.str16()? {
        return Err(ParcelError::Unsupported(info));
    }
    r.str8()?; // name
    let (width, height) = (r.i32()?, r.i32()?);
    if width <= 0 || height <= 0 {
        return Err(ParcelError::Unsupported(format!("display area {width}x{height}")));
    }
    Ok((width, height))
}

struct Client {
    binder: Binder,
    accessibility: RemoteBinder,
    window: RemoteBinder,
    display: RemoteBinder,
    next_interaction: i32,
}

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

/// Run `f` with the shared client; any error drops the connection so the next use starts
/// clean (the system also unregisters us when the connection closes).
fn with_client<T>(f: impl FnOnce(&mut Client) -> io::Result<T>) -> io::Result<T> {
    let mut slot = CLIENT.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(Client::connect()?);
    }
    let result = f(slot.as_mut().unwrap());
    if result.is_err() {
        *slot = None;
    }
    result
}

/// Current display rotation in quarter turns (0..=3).
pub fn rotation() -> io::Result<u8> {
    with_client(Client::rotation).map(|r| r as u8)
}

/// Dump the active window as `uiautomator`-style XML.
pub fn dump() -> io::Result<String> {
    with_client(Client::dump)
}

impl Client {
    fn connect() -> io::Result<Self> {
        let sdk = std::process::Command::new("getprop").arg("ro.build.version.sdk").output()?;
        let sdk = String::from_utf8_lossy(&sdk.stdout).trim().to_string();
        if sdk != API_LEVEL {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("binder UI dump supports API {API_LEVEL}, this is {sdk:?}"),
            ));
        }
        let mut binder = Binder::open()?;
        let accessibility = binder.service("accessibility")?;
        let window = binder.service("window")?;
        let display = binder.service("display")?;
        Ok(Self { binder, accessibility, window, display, next_interaction: 1 })
    }

    /// Display rotation in quarter turns (0..=3).
    fn rotation(&mut self) -> io::Result<i32> {
        let p = ParcelWriter::request("android.view.IWindowManager");
        let reply = self.binder.call(self.window.handle, GET_DEFAULT_DISPLAY_ROTATION, &p, CALL_TIMEOUT)?;
        let mut r = ParcelReader::new(&reply);
        r.exception().map_err(parcel_error)?;
        match r.i32().map_err(parcel_error)? {
            rot @ 0..=3 => Ok(rot),
            other => Err(io::Error::other(format!("implausible display rotation {other}"))),
        }
    }

    /// Size of the area apps can use, in the current rotation: the screen without the
    /// navigation bar. `uiautomator` clips to the same area.
    fn app_area(&mut self) -> io::Result<(i32, i32)> {
        let mut p = ParcelWriter::request("android.hardware.display.IDisplayManager");
        p.i32(0); // default display
        let reply = self.binder.call(self.display.handle, GET_DISPLAY_INFO, &p, CALL_TIMEOUT)?;
        parse_app_area(&reply).map_err(parcel_error)
    }

    /// Register as the UI test automation service and wait for our service connection.
    fn register(&mut self) -> io::Result<RemoteBinder> {
        let stability = self.accessibility.stability;
        let mut p = ParcelWriter::request("android.view.accessibility.IAccessibilityManager");
        p.local_binder(OBJ_OWNER, stability);
        p.local_binder(OBJ_CLIENT, stability);
        p.i32(1); // AccessibilityServiceInfo follows
        p.i32(0); // event types: none, we only query
        p.i32(-1); // package names: all
        p.i32(0x10); // FEEDBACK_GENERIC
        p.i64(0); // notification timeout
        p.i32(0); // non-interactive UI timeout
        p.i32(0); // interactive UI timeout
        // INCLUDE_NOT_IMPORTANT_VIEWS | REPORT_VIEW_IDS | FORCE_DIRECT_BOOT_AWARE
        p.i32(0x2 | 0x10 | 0x10000);
        p.i32(0); // crashed
        p.str16(None); // component name
        p.str16(None); // resolve info
        p.str16(None); // settings activity
        p.i32(1); // CAPABILITY_CAN_RETRIEVE_WINDOW_CONTENT
        p.i32(0); // summary resource
        p.str16(None); // summary
        p.i32(0); // description resource
        p.i32(0); // animated image
        p.i32(0); // html description
        p.str16(None); // description
        p.i32(0); // is accessibility tool
        p.i32(1); // FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES
        let reply = self
            .binder
            .call(self.accessibility.handle, REGISTER_UI_TEST_AUTOMATION, &p, CALL_TIMEOUT)?;
        ParcelReader::new(&reply).exception().map_err(parcel_error)?;

        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(call) = self.binder.wait_incoming(left)? else {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no accessibility connection"));
            };
            if (call.object, call.code) == (OBJ_CLIENT, CLIENT_INIT) {
                let mut r = ParcelReader::new(&call.data);
                r.skip_interface_token().map_err(parcel_error)?;
                if let Some(connection) = r.binder().map_err(parcel_error)? {
                    return Ok(connection);
                }
                // An `init` without connection ends the previous registration.
            }
        }
    }

    fn unregister(&mut self) -> io::Result<()> {
        let mut p = ParcelWriter::request("android.view.accessibility.IAccessibilityManager");
        p.local_binder(OBJ_CLIENT, self.accessibility.stability);
        let reply = self
            .binder
            .call(self.accessibility.handle, UNREGISTER_UI_TEST_AUTOMATION, &p, CALL_TIMEOUT)?;
        ParcelReader::new(&reply).exception().map_err(parcel_error)
    }

    fn dump(&mut self) -> io::Result<String> {
        let rotation = self.rotation()?;
        let (width, height) = self.app_area()?;
        let connection = self.register()?;
        let fetched = self.fetch_tree(connection);
        self.binder.release(connection);
        self.unregister()?;
        let (root, nodes) = fetched?;
        Ok(nodes_to_xml(root, &nodes, rotation, width, height))
    }

    /// Fetch the whole tree of the active window. Each request returns a node and up to 50 of
    /// its descendants; whatever is still missing is requested next.
    fn fetch_tree(&mut self, connection: RemoteBinder) -> io::Result<(i64, HashMap<i64, NodeInfo>)> {
        let deadline = Instant::now() + DUMP_TIMEOUT;
        let mut nodes = HashMap::new();
        // Apps announce their windows only once accessibility is on, which our registration
        // just caused: the active window can take a moment to appear.
        let root_deadline = Instant::now() + ROOT_TIMEOUT;
        let root = loop {
            if let Some(root) = self.fetch(connection, ROOT_NODE_ID, &mut nodes, deadline)? {
                break root;
            }
            if Instant::now() >= root_deadline {
                return Err(io::Error::other("the active window has no root node"));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut pending = vec![root];
        let mut visited = HashSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            if !nodes.contains_key(&id) {
                if nodes.len() >= MAX_NODES {
                    return Err(io::Error::other(format!("UI tree has more than {MAX_NODES} nodes")));
                }
                // The view can disappear while we read; keep an empty (invisible) entry.
                if self.fetch(connection, id, &mut nodes, deadline)? != Some(id) {
                    nodes.entry(id).or_insert_with(|| NodeInfo { id, ..Default::default() });
                }
            }
            // Depth first, in order: that is also how the prefetch walks the tree.
            pending.extend(nodes[&id].children.iter().rev());
        }
        Ok((root, nodes))
    }

    /// Request `id` and its descendants into `nodes`; returns the id of the node found.
    fn fetch(
        &mut self,
        connection: RemoteBinder,
        id: i64,
        nodes: &mut HashMap<i64, NodeInfo>,
        deadline: Instant,
    ) -> io::Result<Option<i64>> {
        let interaction = self.next_interaction;
        self.next_interaction = self.next_interaction.wrapping_add(1).max(1);
        let mut p = ParcelWriter::request("android.accessibilityservice.IAccessibilityServiceConnection");
        p.i32(ACTIVE_WINDOW_ID);
        p.i64(id);
        p.i32(interaction);
        p.local_binder(OBJ_CALLBACK, self.accessibility.stability);
        p.i32(FLAG_PREFETCH_DESCENDANTS);
        p.i64(i64::from(std::process::id()));
        p.i32(0); // no arguments bundle
        let reply = self.binder.call(connection.handle, FIND_NODE_BY_ID, &p, CALL_TIMEOUT)?;
        let mut r = ParcelReader::new(&reply);
        r.exception().map_err(parcel_error)?;
        if r.i32().map_err(parcel_error)? < 0 {
            // No window, or the window is not ours to read.
            return Ok(None);
        }

        let mut found = None;
        loop {
            // Descendants arrive in a second message, right after the node itself. They are
            // not sent at all when none is visible, so do not wait long for them.
            let missing = |nodes: &HashMap<i64, NodeInfo>, id: i64| {
                nodes[&id].children.iter().any(|c| !nodes.contains_key(c))
            };
            let wait = match found {
                None => deadline.saturating_duration_since(Instant::now()),
                Some(id) if missing(nodes, id) => Duration::from_millis(150),
                Some(id) => return Ok(Some(id)),
            };
            let Some(call) = self.binder.wait_incoming(wait)? else {
                return match found {
                    None => Err(io::Error::new(io::ErrorKind::TimedOut, "the app did not answer")),
                    found => Ok(found),
                };
            };
            if call.object != OBJ_CALLBACK {
                continue;
            }
            let mut r = ParcelReader::new(&call.data);
            r.skip_interface_token().map_err(parcel_error)?;
            let received = match call.code {
                RESULT_NODE => NodeInfo::read_optional(&mut r).map(|n| n.into_iter().collect()),
                RESULT_NODES | RESULT_PREFETCH => NodeInfo::read_list(&mut r),
                _ => continue,
            }
            .map_err(parcel_error)?;
            let current = r.i32().map_err(parcel_error)? == interaction;
            let first = received.first().map(|n: &NodeInfo| n.id);
            for node in received {
                nodes.insert(node.id, node);
            }
            if current {
                if call.code == RESULT_PREFETCH {
                    return Ok(found.or(first));
                }
                match first {
                    None => return Ok(None),
                    first => found = first,
                }
            }
        }
    }
}
