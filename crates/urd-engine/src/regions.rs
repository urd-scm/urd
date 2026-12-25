//! The regions of a repository: which folder each protects, who reads and writes it, and so
//! in which namespace the contents of each path are kept.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use urd_store::{Namespace, RegionId};
use urd_types::path::RepoPath;

/// The longest name of a user of a region, in bytes.
pub const MAX_USER_LEN: usize = 255;

/// A region: one folder whose files' contents only its readers read and only its writers
/// write. The folder's paths, sizes and listings stay public: only the bytes of its files,
/// at any depth, are kept in the region's namespace ([`Namespace::Region`]).
///
/// The people are user names, as tokens name them (their `user` fact). A writer is also a
/// reader: the repository keeps every writer among the readers, whatever was asked.
///
/// ```
/// use urd_engine::Region;
/// use urd_store::RegionId;
/// use urd_types::path::RepoPath;
///
/// let hr = Region::new(RegionId::new("hr")?, RepoPath::new("people")?)
///     .reading(["ada"])
///     .writing(["grace"]);
/// assert!(hr.may_read("ada") && !hr.may_write("ada"));
/// assert!(hr.may_read("grace") && hr.may_write("grace"));
/// assert!(!hr.may_read("admin"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Region {
    /// Its id, which names its namespace: the rules of a component of a ref's name.
    pub id: RegionId,
    /// The folder it protects. It never changes: a region over another folder is another
    /// region.
    pub folder: RepoPath,
    /// Who may read the contents of its files.
    pub readers: BTreeSet<String>,
    /// Who may write its files: put contents in its namespace, and make changesets that
    /// change a path in its folder.
    pub writers: BTreeSet<String>,
    /// Where it is in its life: copying the history of its folder into its namespace, or
    /// done. The repository keeps it: what a caller asks for is not looked at.
    pub state: RegionState,
}

/// Where a region is in its life.
///
/// A region declared over a folder that has files in history starts [`Copying`](Self::Copying):
/// the map holds it from then on (new changesets put its folder's contents in its namespace,
/// and reading its namespace needs its readers), while a job of the repository copies the
/// contents of every past version of the folder's files into its namespace, then withdraws
/// the public copies that no public path uses. It is [`Active`](Self::Active) once that is
/// done, and at once over a folder with no file in history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RegionState {
    /// Its namespace holds the contents of its folder's files, past and present.
    #[default]
    Active,
    /// The history of its folder is being copied into its namespace. Meanwhile a reader of
    /// the region asking its namespace for contents not copied yet is given the copy that
    /// was readable before the region, which only its readers get through it.
    Copying(CopyProgress),
}

impl RegionState {
    /// Whether the history of the region's folder is being copied.
    pub const fn is_copying(&self) -> bool {
        matches!(self, Self::Copying(_))
    }
}

/// How far the copy of the history of a region's folder is: what
/// [`RepoApi::regions`](crate::RepoApi::regions) gives of a region that is copying. The
/// record of the regions keeps only that it is copying: each count is zero there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CopyProgress {
    /// The changesets whose trees the copy read.
    pub changesets: u64,
    /// The changesets the repository knew when the copy started: about how many it reads.
    /// Zero until it counted them.
    pub known: u64,
    /// The contents copied into the region's namespace.
    pub copied: u64,
    /// Whether every content is copied, and the public copies that no public path uses are
    /// being withdrawn: the last step.
    pub withdrawing: bool,
}

impl Region {
    /// The region `id` over `folder`, that no one reads or writes.
    pub fn new(id: RegionId, folder: RepoPath) -> Self {
        Self {
            id,
            folder,
            readers: BTreeSet::new(),
            writers: BTreeSet::new(),
            state: RegionState::Active,
        }
    }

    /// The same region, with `users` among its readers.
    #[must_use]
    pub fn reading<U: Into<String>>(mut self, users: impl IntoIterator<Item = U>) -> Self {
        self.readers.extend(users.into_iter().map(Into::into));
        self
    }

    /// The same region, with `users` among its writers.
    #[must_use]
    pub fn writing<U: Into<String>>(mut self, users: impl IntoIterator<Item = U>) -> Self {
        self.writers.extend(users.into_iter().map(Into::into));
        self
    }

    /// The same region, with every writer among its readers too: as the repository keeps
    /// it.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.readers.extend(self.writers.iter().cloned());
        self
    }

    /// Whether `user` may read the contents of its files: a reader, or a writer.
    pub fn may_read(&self, user: &str) -> bool {
        self.readers.contains(user) || self.writers.contains(user)
    }

    /// Whether `user` may write its files.
    pub fn may_write(&self, user: &str) -> bool {
        self.writers.contains(user)
    }

    /// Whether `path` is its folder, or inside it.
    pub fn holds(&self, path: &RepoPath) -> bool {
        is_within(path.as_str(), self.folder.as_str())
    }
}

/// Whether `user` can be a user of a region: 1 to [`MAX_USER_LEN`] bytes, with no comma (a
/// list of users on the command line is separated by commas) and no control character.
pub fn is_user_name(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= MAX_USER_LEN
        && !user.chars().any(|c| c == ',' || c.is_control())
}

/// Whether `path` is `folder`, or inside it.
fn is_within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The regions of a repository, each over one folder. The contents of every file in a
/// region's folder, at any depth, are kept in the region's namespace; every other file's in
/// the public one. Folders may nest: a path in two regions is kept in the namespace of the
/// innermost ([`namespace_of`](Self::namespace_of)), and its readers must read every region
/// that holds it ([`regions_of`](Self::regions_of)), as its writers must write each.
///
/// The map is public: who may read a region's contents is no secret, only the contents
/// are. Names, paths, sizes and listings are never in a region. Cheap to clone. Empty by
/// default: every path is public.
///
/// ```
/// use urd_engine::{Region, RegionMap};
/// use urd_store::{Namespace, RegionId};
/// use urd_types::path::RepoPath;
///
/// let path = |p| RepoPath::new(p).unwrap();
/// let hr = RegionId::new("hr")?;
/// let pay = RegionId::new("pay")?;
/// let map = RegionMap::new()
///     .with(Region::new(hr.clone(), path("people")).reading(["ada", "grace"]))
///     .with(Region::new(pay.clone(), path("people/pay")).reading(["grace"]));
/// assert_eq!(map.namespace_of(&path("people/ada.txt")), Namespace::Region(hr.clone()));
/// assert_eq!(map.namespace_of(&path("people/pay/2026.csv")), Namespace::Region(pay.clone()));
/// assert_eq!(map.namespace_of(&path("peoples.txt")), Namespace::Public);
/// // Nested regions intersect: who reads `people/pay` reads `people` too.
/// assert!(map.may_read("grace", &pay).is_ok());
/// assert_eq!(map.may_read("ada", &pay).err().map(|region| &region.id), Some(&pay));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RegionMap {
    /// Each region, by its folder's path as text.
    folders: Arc<BTreeMap<String, Region>>,
}

impl RegionMap {
    /// No region: every path is public.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same map, with `region`, in place of the region of its id and of the region of
    /// its folder.
    #[must_use]
    pub fn with(mut self, region: Region) -> Self {
        let folders = Arc::make_mut(&mut self.folders);
        folders.retain(|_, known| known.id != region.id);
        folders.insert(region.folder.as_str().to_owned(), region);
        self
    }

    /// The same map, without the region `id`.
    #[must_use]
    pub fn without(mut self, id: &RegionId) -> Self {
        Arc::make_mut(&mut self.folders).retain(|_, known| known.id != *id);
        self
    }

    /// Whether it holds no region.
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }

    /// How many regions it holds.
    pub fn len(&self) -> usize {
        self.folders.len()
    }

    /// Whether it holds the region `id`.
    pub fn contains(&self, id: &RegionId) -> bool {
        self.get(id).is_some()
    }

    /// The region `id`, if it holds it.
    pub fn get(&self, id: &RegionId) -> Option<&Region> {
        self.folders.values().find(|region| region.id == *id)
    }

    /// The region over `folder`, if there is one.
    pub fn at(&self, folder: &RepoPath) -> Option<&Region> {
        self.folders.get(folder.as_str())
    }

    /// Whether the region `id` is copying the history of its folder: false for a region
    /// the map does not hold.
    pub fn is_copying(&self, id: &RegionId) -> bool {
        self.get(id).is_some_and(|region| region.state.is_copying())
    }

    /// Whether some region is copying the history of its folder.
    pub fn any_copying(&self) -> bool {
        self.folders
            .values()
            .any(|region| region.state.is_copying())
    }

    /// The namespace the files of the folder of the region `id` fall in without it: that
    /// of the region around it, or the public one. Where its contents were before it, and
    /// where they go when it is removed.
    pub fn around(&self, id: &RegionId) -> Namespace {
        match self.get(id) {
            Some(region) => self.clone().without(id).namespace_of(&region.folder),
            None => Namespace::Public,
        }
    }

    /// Each region, in the order of their ids.
    pub fn regions(&self) -> Vec<&Region> {
        let mut regions: Vec<&Region> = self.folders.values().collect();
        regions.sort_by(|a, b| a.id.cmp(&b.id));
        regions
    }

    /// The namespace the contents of the file at `path` are kept in: the region of the
    /// innermost folder that holds it (or that is it), else the public namespace. One
    /// lookup per level of the path; none in a map without regions.
    pub fn namespace_of(&self, path: &RepoPath) -> Namespace {
        match self.innermost(path.as_str()) {
            Some(region) => Namespace::Region(region.id.clone()),
            None => Namespace::Public,
        }
    }

    /// Every region whose folder holds the file at `path` (or is it), the outermost first:
    /// who reads the file must read each, who writes it must write each.
    pub fn regions_of(&self, path: &RepoPath) -> Vec<&Region> {
        self.enclosing(path.as_str())
    }

    /// The regions whose folders hold `region`'s (its own included), the outermost first;
    /// none for a region the map does not hold.
    pub fn enclosing_regions(&self, region: &RegionId) -> Vec<&Region> {
        match self.get(region) {
            Some(region) => self.enclosing(region.folder.as_str()),
            None => Vec::new(),
        }
    }

    /// Whether `user` may read the namespace of `region`: a reader of it and of every
    /// region whose folder holds its folder. If not, the outermost region that `user` does
    /// not read. A region the map does not hold is read by no one: it is given as `Ok`, for
    /// the caller to refuse as unknown.
    ///
    /// # Errors
    ///
    /// The region `user` does not read.
    pub fn may_read(&self, user: &str, region: &RegionId) -> Result<(), &Region> {
        match self
            .enclosing_regions(region)
            .into_iter()
            .find(|region| !region.may_read(user))
        {
            Some(denied) => Err(denied),
            None => Ok(()),
        }
    }

    /// Whether `user` may write in the namespace of `region`: as [`may_read`](Self::may_read),
    /// with writers.
    ///
    /// # Errors
    ///
    /// The region `user` does not write.
    pub fn may_write(&self, user: &str, region: &RegionId) -> Result<(), &Region> {
        match self
            .enclosing_regions(region)
            .into_iter()
            .find(|region| !region.may_write(user))
        {
            Some(denied) => Err(denied),
            None => Ok(()),
        }
    }

    /// Whether `user` may change the path `path` in a changeset: a writer of every region
    /// that holds it, and of every region whose folder is inside it, as a file written at a
    /// directory replaces every file under it. If not, the first region `user` does not
    /// write, the outermost first.
    ///
    /// # Errors
    ///
    /// The region `user` does not write.
    pub fn may_change(&self, user: &str, path: &RepoPath) -> Result<(), &Region> {
        if self.folders.is_empty() {
            return Ok(());
        }
        let path = path.as_str();
        let inside = self.below(path);
        match self
            .enclosing(path)
            .into_iter()
            .chain(inside)
            .find(|region| !region.may_write(user))
        {
            Some(denied) => Err(denied),
            None => Ok(()),
        }
    }

    /// Whether the directory `dir` (the root for `""`) is the folder of a region, inside
    /// one, or holds one: whether its files' namespaces depend on where it is.
    pub fn touches(&self, dir: &str) -> bool {
        if self.folders.is_empty() {
            return false;
        }
        dir.is_empty() || self.innermost(dir).is_some() || self.below(dir).next().is_some()
    }

    /// Whether the folder of a region is strictly inside `folder`.
    pub fn has_inside(&self, folder: &RepoPath) -> bool {
        self.below(folder.as_str()).next().is_some()
    }

    /// The region of the innermost folder that holds `path` or is it.
    fn innermost(&self, path: &str) -> Option<&Region> {
        if self.folders.is_empty() {
            return None;
        }
        // The path itself, then each folder above it, the innermost first.
        let mut end = Some(path.len());
        while let Some(at) = end {
            if let Some(region) = self.folders.get(&path[..at]) {
                return Some(region);
            }
            end = path[..at].rfind('/');
        }
        None
    }

    /// The regions whose folders hold `path` or are it, the outermost first.
    fn enclosing(&self, path: &str) -> Vec<&Region> {
        if self.folders.is_empty() {
            return Vec::new();
        }
        let mut found = Vec::new();
        let mut end = Some(path.len());
        while let Some(at) = end {
            if let Some(region) = self.folders.get(&path[..at]) {
                found.push(region);
            }
            end = path[..at].rfind('/');
        }
        found.reverse();
        found
    }

    /// The regions whose folders are strictly inside `dir` (every region for the root).
    fn below<'a>(&'a self, dir: &str) -> impl Iterator<Item = &'a Region> + 'a {
        let start = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        self.folders
            .range(start.clone()..)
            .take_while(move |(folder, _)| folder.starts_with(&start))
            .map(|(_, region)| region)
    }
}

impl fmt::Debug for RegionMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.regions()).finish()
    }
}

impl FromIterator<Region> for RegionMap {
    fn from_iter<I: IntoIterator<Item = Region>>(regions: I) -> Self {
        regions.into_iter().fold(Self::new(), Self::with)
    }
}

/// The regions of a repository as one caller sees them: the map, and which regions the
/// caller reads and writes, nested regions intersecting (a caller reads a region if it reads
/// it and every region around it). A server says it for the user of the caller's token
/// ([`RepoApi::region_access`](crate::RepoApi::region_access)), so that a client never
/// reads its token nor applies the rules itself.
///
/// ```
/// use urd_engine::{Region, RegionAccess, RegionMap};
/// use urd_store::RegionId;
/// use urd_types::path::RepoPath;
///
/// let path = |p| RepoPath::new(p).unwrap();
/// let map = RegionMap::new()
///     .with(Region::new(RegionId::new("hr")?, path("people")).reading(["ada"]))
///     .with(Region::new(RegionId::new("ops")?, path("keys")).writing(["olga"]));
/// let ada = RegionAccess::of(map, Some("ada"));
/// assert!(ada.unread(&path("people/ada.txt")).is_none());
/// assert_eq!(ada.unwritten(&path("people/ada.txt")).map(|r| r.id.as_str()), Some("hr"));
/// // What ada's working copy leaves out.
/// let hidden: Vec<&str> = ada.hidden().iter().map(|r| r.folder.as_str()).collect();
/// assert_eq!(hidden, ["keys"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionAccess {
    /// The regions of the repository.
    pub map: RegionMap,
    /// The regions whose contents the caller reads: readers of them and of every region
    /// around them.
    pub reads: BTreeSet<RegionId>,
    /// The regions whose files the caller writes: writers of them and of every region
    /// around them.
    pub writes: BTreeSet<RegionId>,
}

impl RegionAccess {
    /// The regions `map` as `user` sees them, by the rules of [`RegionMap::may_read`] and
    /// [`RegionMap::may_write`]; with no user, as a repository that checks no one sees them:
    /// every region read and written.
    pub fn of(map: RegionMap, user: Option<&str>) -> Self {
        let ids = map.regions().into_iter().map(|region| &region.id);
        let (reads, writes) = match user {
            None => (ids.clone().cloned().collect(), ids.cloned().collect()),
            Some(user) => (
                ids.clone()
                    .filter(|id| map.may_read(user, id).is_ok())
                    .cloned()
                    .collect(),
                ids.filter(|id| map.may_write(user, id).is_ok())
                    .cloned()
                    .collect(),
            ),
        };
        Self { map, reads, writes }
    }

    /// Whether the repository has no region.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The namespace the contents of the file at `path` are kept in
    /// ([`RegionMap::namespace_of`]).
    pub fn namespace_of(&self, path: &RepoPath) -> Namespace {
        self.map.namespace_of(path)
    }

    /// Whether the caller reads the namespace `ns`: the public one, or a region it reads.
    pub fn may_read_namespace(&self, ns: &Namespace) -> bool {
        ns.region().is_none_or(|region| self.reads.contains(region))
    }

    /// The outermost region holding the file at `path` that the caller does not read, if
    /// any: then the caller reads nothing of the file but its name, size and id.
    pub fn unread(&self, path: &RepoPath) -> Option<&Region> {
        self.map
            .regions_of(path)
            .into_iter()
            .find(|region| !self.reads.contains(&region.id))
    }

    /// The outermost region holding the file at `path` that the caller does not write, if
    /// any: then a changeset of the caller's that changes the file is refused.
    pub fn unwritten(&self, path: &RepoPath) -> Option<&Region> {
        self.map
            .regions_of(path)
            .into_iter()
            .find(|region| !self.writes.contains(&region.id))
    }

    /// The regions the caller does not read whose folders are in no other such region, in
    /// the order of their folders: the folders a working copy of the caller leaves out,
    /// every folder inside them with them.
    pub fn hidden(&self) -> Vec<&Region> {
        self.map
            .folders
            .values()
            .filter(|region| !self.reads.contains(&region.id))
            .filter(|region| {
                // Its outermost region the caller does not read is itself.
                self.unread(&region.folder)
                    .is_some_and(|outer| outer.id == region.id)
            })
            .collect()
    }
}

/// One change of the regions of a repository: an entry of their log
/// ([`RepoApi::region_log`](crate::RepoApi::region_log)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionChange {
    /// Its place in the log: the revision of the transaction that made it. The entries of
    /// the log grow with it.
    pub sequence: u64,
    /// When it was made, in milliseconds since the Unix epoch, as the clock of the engine
    /// said.
    pub millis: i64,
    /// Who made it: the user the engine acted for, if any.
    pub by: Option<String>,
    /// The region changed.
    pub region: RegionId,
    /// The region before: `None` when the change made it.
    pub before: Option<Region>,
    /// The region after: `None` when the change removed it.
    pub after: Option<Region>,
}

/// A page of the log of the regions, the oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionLogPage {
    /// The changes of the page.
    pub changes: Vec<RegionChange>,
    /// Whether more follow: ask again after the sequence of the last.
    pub more: bool,
}
