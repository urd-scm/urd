//! The regions of a repository: which folders each protects, and so in which namespace the
//! contents of each path are kept.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use urd_store::{Namespace, RegionId};
use urd_types::path::RepoPath;

/// The regions of a repository: each folder a region protects, with the region's id. The
/// contents of every file in a folder, at any depth, are kept in the region's namespace
/// ([`Namespace::Region`]); every other file's in the public one. A region may protect
/// several folders, and folders may nest: a path in two regions is kept in the namespace of
/// the innermost ([`namespace_of`](Self::namespace_of)), and [`regions_of`](Self::regions_of)
/// gives them all, the outermost first.
///
/// Names, paths, sizes and listings are never in a region: only the bytes of files are.
/// Cheap to clone. Empty by default: every path is public.
///
/// ```
/// use urd_engine::RegionMap;
/// use urd_store::{Namespace, RegionId};
/// use urd_types::path::RepoPath;
///
/// let hr = RegionId::new("hr")?;
/// let pay = RegionId::new("pay")?;
/// let map = RegionMap::new()
///     .with(&RepoPath::new("people")?, hr.clone())
///     .with(&RepoPath::new("people/pay")?, pay.clone());
/// let path = |p| RepoPath::new(p).unwrap();
/// assert_eq!(map.namespace_of(&path("people/ada.txt")), Namespace::Region(hr.clone()));
/// assert_eq!(map.namespace_of(&path("people/pay/2026.csv")), Namespace::Region(pay.clone()));
/// assert_eq!(map.regions_of(&path("people/pay/2026.csv")), [&hr, &pay]);
/// assert_eq!(map.namespace_of(&path("peoples.txt")), Namespace::Public);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RegionMap {
    /// The region of each folder, by the folder's path as text.
    folders: Arc<BTreeMap<String, RegionId>>,
}

impl RegionMap {
    /// No region: every path is public.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same map, with `folder` protected by `region`, in place of the region it had.
    #[must_use]
    pub fn with(mut self, folder: &RepoPath, region: RegionId) -> Self {
        Arc::make_mut(&mut self.folders).insert(folder.as_str().to_owned(), region);
        self
    }

    /// Whether it holds no region.
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }

    /// Whether `region` protects a folder.
    pub fn contains(&self, region: &RegionId) -> bool {
        self.folders.values().any(|known| known == region)
    }

    /// Each folder protected, with its region, in the order of the folders' paths as text.
    pub fn folders(&self) -> impl Iterator<Item = (&str, &RegionId)> + '_ {
        self.folders
            .iter()
            .map(|(folder, region)| (folder.as_str(), region))
    }

    /// The namespace the contents of the file at `path` are kept in: the region of the
    /// innermost folder protected that holds it (or that is it), else the public namespace.
    /// One lookup per level of the path; none in a map without regions.
    pub fn namespace_of(&self, path: &RepoPath) -> Namespace {
        if self.folders.is_empty() {
            return Namespace::Public;
        }
        let path = path.as_str();
        // The path itself, then each folder above it, the innermost first.
        let mut end = Some(path.len());
        while let Some(at) = end {
            if let Some(region) = self.folders.get(&path[..at]) {
                return Namespace::Region(region.clone());
            }
            end = path[..at].rfind('/');
        }
        Namespace::Public
    }

    /// Every region a folder of which holds the file at `path` (or is it), the outermost
    /// first: who reads the file must be allowed into each.
    pub fn regions_of(&self, path: &RepoPath) -> Vec<&RegionId> {
        if self.folders.is_empty() {
            return Vec::new();
        }
        let path = path.as_str();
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
}

impl fmt::Debug for RegionMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.folders()).finish()
    }
}

impl<F: Into<RepoPath>> FromIterator<(F, RegionId)> for RegionMap {
    fn from_iter<I: IntoIterator<Item = (F, RegionId)>>(folders: I) -> Self {
        folders
            .into_iter()
            .fold(Self::new(), |map, (folder, region)| {
                map.with(&folder.into(), region)
            })
    }
}
