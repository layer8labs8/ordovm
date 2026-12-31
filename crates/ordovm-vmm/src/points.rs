//! Restore points: what a machine was at some moment, to go back to.
//!
//! A point freezes the disk as it is and adds an empty layer for everything that is written from
//! then on (see [`ordovm_dev::virtio::layers`]), so making one takes no time and little space. The
//! point of a running machine has its memory as well, in the same file as a suspended machine.
//!
//! Everything is next to the disk image, in `<image>.points/`:
//! - `index.json`: the points, and which layer is on top of which one
//! - `<n>.img` and `<n>.map`: a layer; the lowest one is the disk image itself
//! - `<n>.dbsnap`: the memory of a point

use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::layers::{LayerFiles, LayeredDisk, merge_down};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LONGEST_NAME: usize = 60;

/// A moment that a machine can go back to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub id: u32,
    pub name: String,
    pub created_unix_secs: u64,
    /// The machine was running, and does so again after going back.
    pub running: bool,
    /// The point that the machine had come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
}

impl Point {
    /// How long ago it was made, for people.
    pub fn age(&self) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let minutes = now.saturating_sub(self.created_unix_secs) / 60;
        match minutes {
            0 => "just now".into(),
            1..60 => format!("{minutes} min ago"),
            60..2880 => format!("{} h ago", minutes / 60),
            _ => format!("{} days ago", minutes / 1440),
        }
    }
}

/// The restore points of a machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointList {
    /// The oldest one first.
    pub points: Vec<Point>,
    /// The one that the machine went on from.
    #[serde(default)]
    pub current: Option<u32>,
    /// What they take on the disk of this computer.
    #[serde(default)]
    pub used_mib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    point: Point,
    /// The layer with the last changes before it.
    layer: u32,
    /// The settings of the machine, which its memory depends on.
    settings: Value,
}

/// The lowest layer has the number 0.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Index {
    /// The last number given to a point or a layer.
    last: u32,
    top: u32,
    current: Option<u32>,
    /// Which layer is right below which one.
    below: BTreeMap<u32, u32>,
    points: Vec<Entry>,
}

impl Index {
    /// Whether it can be true. With a wrong number in it, files of the disk could be deleted.
    fn check(&self) -> io::Result<()> {
        let known = |layer: u32| layer == 0 || self.below.contains_key(&layer);
        let layers = self.below.values().chain([&self.top]).chain(self.points.iter().map(|entry| &entry.layer));
        let numbers = self.below.keys().chain(self.points.iter().map(|entry| &entry.point.id));
        let fine = !self.below.contains_key(&0)
            && layers.copied().all(known)
            && self.points.iter().all(|entry| entry.layer != self.top)
            && numbers.max().is_none_or(|&highest| highest <= self.last)
            && self.last < u32::MAX - 2;
        if !fine {
            return Err(io::Error::other("the list of restore points is damaged"));
        }
        self.below.keys().try_for_each(|&layer| self.chain(layer).map(drop))
    }

    fn next(&mut self) -> u32 {
        self.last += 1;
        self.last
    }

    /// The numbers of the layers of a disk, `top` first.
    fn chain(&self, top: u32) -> io::Result<Vec<u32>> {
        let mut chain = vec![top];
        while let Some(&layer) = chain.last().filter(|&&layer| layer != 0) {
            let below = self.below.get(&layer).filter(|_| chain.len() <= self.below.len());
            chain.push(*below.ok_or_else(|| io::Error::other(format!("layer {layer} of the disk is missing")))?);
        }
        Ok(chain)
    }
}

/// The restore points of one disk.
pub struct DiskPoints {
    disk: PathBuf,
    dir: PathBuf,
}

/// Held while the index is changed.
struct IndexLock {
    _file: File,
}

fn text(what: &str) -> impl Fn(io::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

impl DiskPoints {
    pub fn new(disk: &Path) -> Self {
        let mut dir = disk.as_os_str().to_owned();
        dir.push(".points");
        Self { disk: disk.into(), dir: dir.into() }
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    fn state_path(&self, point: u32) -> PathBuf {
        self.dir.join(format!("{point}.dbsnap"))
    }

    fn layer(&self, id: u32) -> LayerFiles {
        match id {
            0 => LayerFiles { image: self.disk.clone(), map: None },
            _ => LayerFiles {
                image: self.dir.join(format!("{id}.img")),
                map: Some(self.dir.join(format!("{id}.map"))),
            },
        }
    }

    fn remove_layer(&self, id: u32) {
        let files = self.layer(id);
        for file in std::iter::once(files.image).chain(files.map) {
            remove(&file);
        }
    }

    fn read(&self) -> io::Result<Index> {
        match fs::read(self.index_path()) {
            Ok(bytes) => {
                let index: Index = serde_json::from_slice(&bytes)?;
                index.check()?;
                Ok(index)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.has_written_layers() => Ok(Index::default()),
            Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", self.index_path().display()))),
        }
    }

    /// Without the index, a machine must not go on from its oldest disk: that would spoil what is
    /// on top of it. Empty layers are what is left of the first point when making it was interrupted.
    fn has_written_layers(&self) -> bool {
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|file| file.path());
        let mut maps = files.filter(|path| path.extension().is_some_and(|e| e == "map"));
        maps.any(|map| fs::read(map).map_or(true, |bits| bits.iter().any(|&b| b != 0)))
    }

    /// Files that belong to nothing: making a point was interrupted.
    fn leftovers(&self, index: &Index) -> Vec<PathBuf> {
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let unknown = files.filter(|file| {
            let name = file.file_name();
            let Some((number, kind)) = name.to_str().and_then(|name| name.split_once('.')) else { return false };
            number.parse::<u32>().is_ok_and(|id| match kind {
                "img" | "map" => !index.below.contains_key(&id),
                "dbsnap" => !index.points.iter().any(|entry| entry.point.id == id),
                _ => kind == "dbsnap.tmp",
            })
        });
        unknown.map(|file| file.path()).collect()
    }

    /// The new index counts from the moment that it has its name.
    fn save(&self, index: &Index) -> io::Result<()> {
        let temporary = self.dir.join("index.json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(index)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, self.index_path())
    }

    /// The points can be changed by the process of a running machine and by others.
    fn lock(&self) -> Result<IndexLock, String> {
        let failed = text("restore points");
        fs::create_dir_all(&self.dir).map_err(&failed)?;
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(self.dir.join("index.lock"));
        let file = file.map_err(&failed)?;
        file.lock().map_err(&failed)?;
        Ok(IndexLock { _file: file })
    }

    fn open_top(&self, index: &Index, writable: bool) -> io::Result<LayeredDisk> {
        let layers: Vec<_> = index.chain(index.top)?.into_iter().map(|id| self.layer(id)).collect();
        LayeredDisk::open(&layers, writable)
    }

    /// The disk as it is now.
    pub fn open(&self, mode: DiskMode) -> io::Result<LayeredDisk> {
        self.open_top(&self.read()?, mode == DiskMode::Persistent)
    }

    pub fn list(&self) -> Result<PointList, String> {
        let index = self.read().map_err(text("restore points"))?;
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        Ok(PointList {
            points: index.points.into_iter().map(|entry| entry.point).collect(),
            current: index.current,
            used_mib: files.filter_map(|file| crate::disk_space::used_mib(&file.path())).sum(),
        })
    }

    /// Make a point called `name` of a machine with these `settings`. If the machine is running,
    /// `save_memory` writes its memory to a file and returns `true`; it must not run on before it
    /// has got the new disk from `switch_disk`.
    pub fn add(
        &self,
        name: &str,
        settings: Value,
        save_memory: impl FnOnce(&Path) -> Result<bool, String>,
        switch_disk: impl FnOnce(LayeredDisk),
    ) -> Result<Point, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > LONGEST_NAME || name.chars().any(char::is_control) {
            return Err(format!("the name of a restore point has 1 to {LONGEST_NAME} characters"));
        }
        let _lock = self.lock()?;
        let failed = text("restore point");
        let mut index = self.read().map_err(&failed)?;
        if index.points.iter().any(|p| p.point.name == name) {
            return Err(format!("there is already a restore point `{name}`"));
        }
        let (id, layer) = (index.next(), index.next());
        let state = self.state_path(id);
        let result = save_memory(&state).and_then(|running| {
            let len = self.disk.metadata().map_err(&failed)?.len();
            self.layer(layer).create(len).map_err(&failed)?;
            let point = Point {
                id,
                name: name.into(),
                created_unix_secs: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                running,
                parent: index.current,
            };
            index.points.push(Entry { point: point.clone(), layer: index.top, settings });
            index.below.insert(layer, index.top);
            (index.top, index.current) = (layer, Some(id));
            let disk = self.open_top(&index, true).map_err(&failed)?;
            self.save(&index).map_err(&failed)?;
            switch_disk(disk);
            Ok(point)
        });
        if result.is_err() {
            remove(&state);
            self.remove_layer(layer);
        }
        result
    }

    /// [`Self::add`] for a machine that is off, or suspended into the file `suspended`.
    pub fn add_stopped(&self, name: &str, settings: Value, suspended: &Path) -> Result<Point, String> {
        let keep = |state: &Path| match suspended.is_file() {
            true => share_file(suspended, state).map(|()| true).map_err(text("restore point")),
            false => Ok(false),
        };
        self.add(name, settings, keep, drop)
    }

    /// Make the disk what it was at the point `id`. If that has the memory of the machine too, it
    /// becomes the file `suspended`. What the machine is now is lost. Returns its settings.
    pub fn go_back(&self, id: u32, suspended: &Path) -> Result<(Point, Value), String> {
        let _lock = self.lock()?;
        let failed = text("going back");
        let mut index = self.read().map_err(&failed)?;
        let Entry { point, layer, settings } = index.find(id)?.clone();
        if point.running && !self.state_path(id).is_file() {
            return Err(format!("the memory of the restore point `{}` is missing", point.name));
        }
        let (old, new) = (index.top, index.next());
        let len = self.disk.metadata().map_err(&failed)?.len();
        self.layer(new).create(len).map_err(&failed)?;
        index.below.insert(new, layer);
        // Nothing is ever on the top layer, and no point has it.
        index.below.remove(&old);
        (index.top, index.current) = (new, Some(id));
        if let Err(e) = self.open_top(&index, true) {
            self.remove_layer(new);
            return Err(failed(e));
        }
        // What the machine is now stays complete until the new index counts: its memory gets another
        // name, and that of the point is already next to it.
        let (aside, next) = (beside(suspended, "old"), beside(suspended, "next"));
        let commit = || -> io::Result<()> {
            if point.running {
                share_file(&self.state_path(id), &next)?;
            }
            if suspended.is_file() {
                fs::rename(suspended, &aside)?;
            }
            self.save(&index)
        };
        if let Err(e) = commit() {
            if aside.is_file() {
                let _ = fs::rename(&aside, suspended);
            }
            remove(&next);
            self.remove_layer(new);
            return Err(failed(e));
        }
        if point.running {
            fs::rename(&next, suspended).map_err(&failed)?;
        }
        remove(&aside);
        self.remove_layer(old);
        Ok((point, settings))
    }

    /// Forget the point `id`. Its disk space is only free after [`Self::tidy`].
    pub fn remove(&self, id: u32) -> Result<(), String> {
        let _lock = self.lock()?;
        let failed = text("removing the restore point");
        let mut index = self.read().map_err(&failed)?;
        let parent = index.find(id)?.point.parent;
        index.points.retain(|entry| entry.point.id != id);
        let later = index.points.iter_mut().map(|entry| &mut entry.point.parent);
        for from in later.chain([&mut index.current]).filter(|from| **from == Some(id)) {
            *from = parent;
        }
        self.save(&index).map_err(&failed)?;
        remove(&self.state_path(id));
        Ok(())
    }

    /// Whether [`Self::tidy`] has something to do.
    pub fn is_untidy(&self) -> bool {
        let untidy = |index: Index| index.unneeded().is_some() || index.points.is_empty() || !self.leftovers(&index).is_empty();
        self.dir.exists() && self.read().is_ok_and(untidy)
    }

    /// Put layers together that no point needs apart any more. The machine must not be running.
    /// This can take minutes; when it is interrupted, nothing is lost.
    pub fn tidy(&self) -> Result<(), String> {
        if !self.dir.exists() {
            return Ok(());
        }
        let lock = self.lock()?;
        let failed = text("restore points");
        let mut index = self.read().map_err(&failed)?;
        while let Some((layer, above)) = index.unneeded() {
            let gone = above.unwrap_or(layer);
            if let Some(above) = above {
                merge_down(&self.layer(above), &self.layer(layer)).map_err(&failed)?;
                index.replace(above, layer);
            }
            if above.is_none() {
                index.below.remove(&layer);
            }
            self.save(&index).map_err(&failed)?;
            self.remove_layer(gone);
        }
        if index.points.is_empty() && index.below.is_empty() {
            drop(lock);
            let _ = fs::remove_dir_all(&self.dir);
            return Ok(());
        }
        self.leftovers(&index).iter().for_each(|file| remove(file));
        Ok(())
    }
}

impl Index {
    fn find(&self, id: u32) -> Result<&Entry, String> {
        self.points.iter().find(|entry| entry.point.id == id).ok_or_else(|| format!("there is no restore point {id}"))
    }

    /// A layer that no point has and that does not have several others on it, with the one on it.
    fn unneeded(&self) -> Option<(u32, Option<u32>)> {
        let layers = std::iter::once(0).chain(self.below.keys().copied());
        layers.filter(|&layer| layer != self.top && self.points.iter().all(|entry| entry.layer != layer)).find_map(|layer| {
            let mut above = self.below.iter().filter(|&(_, &below)| below == layer).map(|(&id, _)| id);
            match (above.next(), above.next()) {
                (None, _) => (layer != 0).then_some((layer, None)),
                (Some(only), None) => Some((layer, Some(only))),
                _ => None,
            }
        })
    }

    /// The content of the layer `from` is in `to` now, which was right below it.
    fn replace(&mut self, from: u32, to: u32) {
        self.below.remove(&from);
        let layers = self.below.values_mut().chain(self.points.iter_mut().map(|entry| &mut entry.layer));
        for layer in layers.chain([&mut self.top]).filter(|layer| **layer == from) {
            *layer = to;
        }
    }
}

fn remove(file: &Path) {
    match fs::remove_file(file) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => tracing::warn!("{}: {e}", file.display()),
        _ => {}
    }
}

fn beside(file: &Path, what: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(format!(".{what}"));
    name.into()
}

/// Give a file that is never changed a second name, or copy it where that does not work.
fn share_file(from: &Path, to: &Path) -> io::Result<()> {
    remove(to);
    fs::hard_link(from, to).or_else(|_| fs::copy(from, to).map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Setup {
        dir: PathBuf,
        points: DiskPoints,
    }

    impl Setup {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ordovm-points-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("disk.img"), vec![b'-'; 64 << 10]).unwrap();
            Self { points: DiskPoints::new(&dir.join("disk.img")), dir }
        }

        fn suspended(&self) -> PathBuf {
            self.dir.join("suspended")
        }

        fn write(&self, block: u64, what: &str) {
            let mut disk = self.points.open(DiskMode::Persistent).unwrap();
            disk.write(block * 4096, &[what.as_bytes()[0]; 4096]).unwrap();
        }

        /// One letter for each of the first blocks.
        fn disk(&self) -> String {
            let disk = self.points.open(DiskMode::ReadOnly).unwrap();
            let mut byte = [0];
            (0..6).map(|block| disk.read(block * 4096 + 9, &mut byte).map(|()| char::from(byte[0])).unwrap()).collect()
        }

        fn add(&self, name: &str) -> u32 {
            self.points.add_stopped(name, json!({ "was": name }), &self.suspended()).unwrap().id
        }

        fn go_back(&self, id: u32) {
            self.points.go_back(id, &self.suspended()).unwrap();
        }

        fn files(&self) -> usize {
            fs::read_dir(self.dir.join("disk.img.points")).map_or(0, |files| files.count())
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_disk_goes_back_and_forth() {
        let t = Setup::new("back");
        t.write(0, "a");
        let first = t.add("first");
        t.write(1, "b");
        let second = t.add("second");
        t.write(0, "c");
        assert_eq!(t.disk(), "cb----");
        t.go_back(first);
        assert_eq!(t.disk(), "a-----");
        t.write(2, "d");
        let branch = t.add("branch");
        t.go_back(second);
        assert_eq!(t.disk(), "ab----");
        t.go_back(branch);
        assert_eq!(t.disk(), "a-d---");
        let list = t.points.list().unwrap();
        let of = |id| list.points.iter().find(|p| p.id == id).unwrap().parent;
        assert_eq!((of(first), of(second), of(branch), list.current), (None, Some(first), Some(first), Some(branch)));
    }

    #[test]
    fn removed_points_leave_nothing_behind() {
        let t = Setup::new("remove");
        t.write(0, "a");
        let first = t.add("first");
        t.write(1, "b");
        let second = t.add("second");
        t.write(2, "c");
        let third = t.add("third");
        t.go_back(second);
        t.write(3, "d");
        // Two others are on top of what the second one froze: it has to stay for now.
        t.points.remove(second).unwrap();
        assert_eq!(t.disk(), "ab-d--");
        t.points.tidy().unwrap();
        assert_eq!(t.disk(), "ab-d--");
        assert_eq!(t.points.list().unwrap().current, Some(first));
        t.points.remove(first).unwrap();
        t.points.tidy().unwrap();
        assert!(!t.points.is_untidy());
        t.go_back(third);
        assert_eq!(t.disk(), "abc---");
        t.points.remove(third).unwrap();
        assert!(t.points.is_untidy());
        assert_eq!(t.disk(), "abc---");
        t.points.tidy().unwrap();
        assert_eq!((t.disk().as_str(), t.files()), ("abc---", 0));
        assert_eq!(t.points.list().unwrap(), PointList::default());
        // From here on it is an ordinary image again.
        assert_eq!(fs::read(t.dir.join("disk.img")).unwrap()[4096], b'b');
    }

    #[test]
    fn memory_and_settings_come_back_too() {
        let t = Setup::new("memory");
        let off = t.add("off");
        fs::write(t.suspended(), "memory").unwrap();
        let on = t.add("on");
        assert_eq!(fs::read(t.suspended()).unwrap(), b"memory");
        assert!(t.points.add_stopped("on", json!(null), &t.suspended()).unwrap_err().contains("already"));
        let (point, settings) = t.points.go_back(off, &t.suspended()).unwrap();
        assert_eq!((point.running, settings), (false, json!({ "was": "off" })));
        assert!(!t.suspended().exists());
        for _ in 0..2 {
            assert!(t.points.go_back(on, &t.suspended()).unwrap().0.running);
            // The machine goes on from that file and removes it.
            assert_eq!(fs::read(t.suspended()).unwrap(), b"memory");
            fs::remove_file(t.suspended()).unwrap();
        }
        assert!(t.points.go_back(99, &t.suspended()).is_err());
    }

    #[test]
    fn going_back_fails_without_losing_the_present() {
        let t = Setup::new("present");
        t.write(0, "a");
        fs::write(t.suspended(), "then").unwrap();
        let first = t.add("first");
        t.write(0, "b");
        // A new file, as a suspended machine writes it: the point shares the old one.
        fs::remove_file(t.suspended()).unwrap();
        fs::write(t.suspended(), "now").unwrap();
        let files = t.files();
        // The new index cannot be written.
        let block = t.dir.join("disk.img.points/index.json.tmp");
        fs::create_dir(&block).unwrap();
        assert!(t.points.go_back(first, &t.suspended()).is_err());
        fs::remove_dir(&block).unwrap();
        assert_eq!((t.disk().as_str(), fs::read(t.suspended()).unwrap().as_slice(), t.files()), ("b-----", &b"now"[..], files));
        t.go_back(first);
        assert_eq!((t.disk().as_str(), fs::read(t.suspended()).unwrap().as_slice()), ("a-----", &b"then"[..]));
        assert_eq!(fs::read_dir(&t.dir).unwrap().count(), 3);
    }

    #[test]
    fn a_missing_or_damaged_list_deletes_nothing() {
        let t = Setup::new("list");
        t.write(0, "a");
        let first = t.add("first");
        t.write(0, "b");
        t.add("second");
        t.write(0, "c");
        let (list, files) = (t.dir.join("disk.img.points/index.json"), t.files());
        let good = fs::read_to_string(&list).unwrap();
        let top = good.lines().find(|line| line.contains("\"top\"")).unwrap();
        let bad = [good.replace(top, "  \"top\": 0,"), good.replace(top, "  \"top\": 77,"), "{}x".into()];
        for text in bad {
            fs::write(&list, text).unwrap();
            assert!(t.points.go_back(first, &t.suspended()).is_err() && t.points.tidy().is_err() && !t.points.is_untidy());
            assert!(t.points.open(DiskMode::Persistent).is_err());
            assert_eq!(t.files(), files);
        }
        fs::remove_file(&list).unwrap();
        assert!(t.points.tidy().is_err() && t.points.open(DiskMode::Persistent).is_err());
        fs::write(&list, good).unwrap();
        assert_eq!((t.disk().as_str(), t.files()), ("c-----", files));
        t.go_back(first);
        assert_eq!(t.disk(), "a-----");
    }

    #[test]
    fn half_a_memory_file_is_cleaned_away() {
        let t = Setup::new("half");
        t.add("first");
        let before = t.files();
        fs::write(t.dir.join("disk.img.points/3.dbsnap.tmp"), "half").unwrap();
        t.points.tidy().unwrap();
        assert_eq!(t.files(), before);
    }

    #[test]
    fn a_failure_leaves_everything_as_it_was() {
        let t = Setup::new("failure");
        t.write(0, "a");
        let first = t.add("first");
        t.write(0, "b");
        let before = (t.points.list().unwrap(), t.files());
        let failed = t.points.add("bad", json!(null), |state| {
            fs::write(state, "half").unwrap();
            Err("disk full".into())
        }, drop);
        assert_eq!(failed.unwrap_err(), "disk full");
        for name in ["", "  ", "a\nb", &"n".repeat(61)] {
            assert!(t.points.add_stopped(name, json!(null), &t.suspended()).is_err(), "{name:?}");
        }
        assert_eq!((t.points.list().unwrap(), t.files()), before);
        assert_eq!(t.disk(), "b-----");
        // What was interrupted is cleaned away.
        fs::write(t.dir.join("disk.img.points/77.img"), "x").unwrap();
        fs::write(t.dir.join("disk.img.points/78.dbsnap"), "x").unwrap();
        t.points.tidy().unwrap();
        assert_eq!(t.files(), before.1);
        t.go_back(first);
        assert_eq!(t.disk(), "a-----");
    }
}
