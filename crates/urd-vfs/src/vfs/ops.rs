//! The calls of a mount: [`RequestFs`] for [`Vfs`].

use std::sync::Arc;
use std::time::SystemTime;

use urd_env::{Env, File as _, FileOf};
use urd_types::id::ContentId;
use urd_types::path::Name;

use crate::error::Errno;
use crate::journal::JournalKind;
use crate::overlay::{Durability, Overlay};
use crate::request::{
    Attr, DirEntry, Entry, Kind, OpenFlags, Opened, ROOT, RenameFlags, RequestFs, SetAttr, StatFs,
    TimeSet,
};
use crate::source::Source;
use crate::vfs::Vfs;
use crate::vfs::state::{
    Body, Content, DirBody, FileBody, Handle, LINK_PERM, LinkBody, Node, State, Stop,
};

/// A name as the kernel gives it, checked.
fn name_of(bytes: &[u8]) -> Result<Name, Errno> {
    if bytes.len() > urd_types::path::MAX_NAME_LEN {
        return Err(Errno::NameTooLong);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Errno::IlSeq)?;
    Name::new(text).map_err(|_| Errno::Inval)
}

fn io(error: &std::io::Error) -> Stop {
    Stop::Fail(Errno::of_io(error))
}

/// What `lookup` looks for.
enum Wanted {
    Itself,
    Parent,
    Named(Name),
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    fn now(&self) -> SystemTime {
        self.env.now()
    }

    fn writable(state: &State<FileOf<E>>) -> Result<(), Stop> {
        if state.broken {
            Err(Errno::Io.into())
        } else {
            Ok(())
        }
    }

    /// The entry of `ino`, with one more lookup, if they are counted.
    fn entry(state: &mut State<FileOf<E>>, ino: u64) -> Result<Entry, Stop> {
        if !state.uncounted {
            state.node_mut(ino)?.lookups += 1;
        }
        Ok(Entry {
            attr: state.attr(ino)?,
            generation: 0,
        })
    }

    /// Copies the file `ino` into the overlay if its content is still the base's: empty,
    /// if `empty`, without reading the base's. Stops for the content if the cache lacks it.
    fn copy_up(&self, state: &mut State<FileOf<E>>, ino: u64, empty: bool) -> Result<(), Stop> {
        let node = state.node(ino)?;
        let Body::File(body) = &node.body else {
            return Err(Errno::Inval.into());
        };
        let Content::Base { id, size, .. } = body.content else {
            return Ok(());
        };
        let empty = empty || size == 0;
        if !empty && self.cache.open_content(id).map_err(|e| io(&e))?.is_none() {
            return Err(Stop::Content(id));
        }
        // The file numbered as the inode, unless a move of the base let it go and its
        // removal may not be done yet.
        let key = if state.retired.contains(&ino) {
            state.alloc(1)
        } else {
            ino
        };
        let file = if empty {
            self.overlay.create_file(key).map_err(|e| io(&e))?
        } else {
            match self.overlay.copy_file(key, &self.cache.path(id)) {
                Ok(file) => file,
                // Evicted from the cache since the look above: fetched again.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && self.cache.open_content(id).map_err(|e| io(&e))?.is_none() =>
                {
                    return Err(Stop::Content(id));
                }
                Err(error) => return Err(io(&error)),
            }
        };
        let node = state.node_mut(ino)?;
        let Body::File(body) = &mut node.body else {
            return Err(Errno::Inval.into());
        };
        body.content = Content::Overlay {
            file: Arc::new(file),
            size: if empty { 0 } else { size },
            key,
        };
        body.hash = Some(if empty { ContentId::of(b"") } else { id });
        body.copied = (!empty).then_some((id, size));
        body.generation += 1;
        if body.backed {
            state
                .invalidations
                .push(crate::vfs::Invalidation::Inode { ino });
        }
        if !empty {
            state.lagging.insert(ino);
        }
        state.own(ino)?;
        state.record(ino)
    }

    /// Cuts the file `ino` to `size`, copying it into the overlay first.
    fn cut(&self, state: &mut State<FileOf<E>>, ino: u64, size: u64) -> Result<(), Stop> {
        self.copy_up(state, ino, size == 0)?;
        let now = self.now();
        let node = state.node_mut(ino)?;
        let Body::File(body) = &mut node.body else {
            return Err(Errno::Inval.into());
        };
        if let Content::Overlay {
            file, size: len, ..
        } = &mut body.content
            && *len != size
        {
            file.set_len(size).map_err(|e| io(&e))?;
            *len = size;
            body.hash = None;
            body.generation += 1;
        }
        node.mtime = now;
        node.ctime = now;
        Ok(())
    }

    /// Opens the file `ino`, which is in memory.
    fn open_in(
        &self,
        state: &mut State<FileOf<E>>,
        ino: u64,
        flags: OpenFlags,
    ) -> Result<Opened, Stop> {
        match state.node(ino)?.kind() {
            Kind::Dir => return Err(Errno::IsDir.into()),
            Kind::Symlink => return Err(Errno::Loop.into()),
            Kind::File => {}
        }
        let write = flags.write || flags.truncate;
        if write {
            Self::writable(state)?;
            if flags.truncate {
                let path = state.path(ino);
                self.cut(state, ino, 0)?;
                state.own(ino)?;
                state.record(ino)?;
                state.log(JournalKind::Modified, path);
            } else {
                self.copy_up(state, ino, false)?;
            }
        } else {
            let node = state.node(ino)?;
            if let Body::File(FileBody {
                content: Content::Base { id, file: None, .. },
                ..
            }) = &node.body
            {
                let id = *id;
                let file = self
                    .cache
                    .open_content(id)
                    .map_err(|e| io(&e))?
                    .ok_or(Stop::Content(id))?;
                if let Body::File(FileBody {
                    content: Content::Base { file: slot, .. },
                    ..
                }) = &mut state.node_mut(ino)?.body
                {
                    *slot = Some(Arc::new(file));
                }
            }
        }
        let fh = state.next_fh;
        state.next_fh += 1;
        state.handles.insert(
            fh,
            Handle {
                ino,
                read: flags.read || !flags.write,
                write: flags.write,
                append: flags.append,
                listing: None,
            },
        );
        let node = state.node_mut(ino)?;
        node.opens += 1;
        let Body::File(body) = &mut node.body else {
            return Err(Errno::Inval.into());
        };
        let size = body.content.size();
        let (keep_cache, backing) = match &body.content {
            Content::Base { id, .. } => {
                body.backed = true;
                (true, Some(self.cache.path(*id)))
            }
            Content::Overlay { key, .. } => (false, self.overlay.file_path(*key)),
        };
        Ok(Opened {
            fh,
            keep_cache,
            backing: if flags.write { None } else { backing },
            size,
        })
    }

    /// The handle `fh` on `ino`.
    fn handle(state: &State<FileOf<E>>, ino: u64, fh: u64) -> Result<&Handle, Stop> {
        match state.handles.get(&fh) {
            Some(handle) if handle.ino == ino => Ok(handle),
            _ => Err(Errno::BadF.into()),
        }
    }

    /// Writes the record of `ino` if writes changed its times.
    fn settle(state: &mut State<FileOf<E>>, ino: u64) -> Result<(), Stop> {
        let node = state.node(ino)?;
        if node.changed && matches!(&node.body, Body::File(file) if file.dirty) {
            state.record(ino)?;
        }
        Ok(())
    }

    /// Makes the new inode `node` the entry `name` of `dir`, and gives its entry.
    fn make(
        &self,
        state: &mut State<FileOf<E>>,
        dir: u64,
        name: Name,
        node: Node<FileOf<E>>,
        ino: u64,
    ) -> Result<Entry, Stop> {
        state.nodes.insert(ino, node);
        state.own(dir)?;
        state.touch(dir, self.now())?;
        state.record(ino)?;
        state.attach(dir, name, ino)?;
        let path = state.path(ino);
        state.log(JournalKind::Created, path);
        Self::entry(state, ino)
    }

    fn new_node(&self, name: Name, perm: u16, body: Body<FileOf<E>>) -> Node<FileOf<E>> {
        let now = self.now();
        Node {
            parent: 0,
            name,
            lookups: 0,
            opens: 0,
            children: 0,
            changed: true,
            perm,
            mtime: now,
            ctime: now,
            body,
        }
    }

    /// The new name `name` of `dir`: free, or the error that says why not.
    fn free(&self, state: &mut State<FileOf<E>>, dir: u64, name: &Name) -> Result<(), Stop> {
        state.ensure_live(dir)?;
        match state.find(dir, name.as_str(), self.options.case_insensitive)? {
            Some(_) => Err(Errno::Exist.into()),
            None => Ok(()),
        }
    }

    fn rename_in(
        &self,
        state: &mut State<FileOf<E>>,
        parent: u64,
        name: &Name,
        new_parent: u64,
        new_name: &Name,
        flags: RenameFlags,
    ) -> Result<(), Stop> {
        if flags.no_replace && flags.exchange {
            return Err(Errno::Inval.into());
        }
        Self::writable(state)?;
        let ci = self.options.case_insensitive;
        state.ensure_live(parent)?;
        state.ensure_live(new_parent)?;
        state.load_dir(parent)?;
        state.load_dir(new_parent)?;
        let (src, src_name) = state.find(parent, name.as_str(), ci)?.ok_or(Errno::NoEnt)?;
        let dst = state.find(new_parent, new_name.as_str(), ci)?;
        let src_dir = state.node(src)?.kind() == Kind::Dir;
        if src_dir && state.is_under(new_parent, src) {
            return Err(Errno::Inval.into());
        }
        let now = self.now();
        let from = state.path(src);
        if flags.exchange {
            let (dst, dst_name) = dst.ok_or(Errno::NoEnt)?;
            if state.node(dst)?.kind() == Kind::Dir && state.is_under(parent, dst) {
                return Err(Errno::Inval.into());
            }
            if src == dst {
                return Ok(());
            }
            let to = state.path(dst);
            state.own(parent)?;
            state.own(new_parent)?;
            state.touch(parent, now)?;
            state.touch(new_parent, now)?;
            state.detach(parent, &src_name, src)?;
            state.detach(new_parent, &dst_name, dst)?;
            state.attach(new_parent, dst_name, src)?;
            state.attach(parent, src_name, dst)?;
            for ino in [src, dst] {
                state.node_mut(ino)?.ctime = now;
                state.own(ino)?;
                state.record(ino)?;
            }
            if let (Some(from), Some(to)) = (from, to) {
                state.log(
                    JournalKind::Renamed { from: from.clone() },
                    Some(to.clone()),
                );
                state.log(JournalKind::Renamed { from: to }, Some(from));
            }
            return Ok(());
        }
        if let Some((dst, dst_name)) = &dst {
            if *dst == src {
                if parent == new_parent && src_name != *new_name {
                    // A change of case only, where case doesn't count.
                    state.own(parent)?;
                    state.touch(parent, now)?;
                    state.detach(parent, &src_name, src)?;
                    state.attach(parent, new_name.clone(), src)?;
                    state.own(src)?;
                    state.record(src)?;
                    let to = state.path(src);
                    if let Some(from) = from {
                        state.log(JournalKind::Renamed { from }, to);
                    }
                }
                return Ok(());
            }
            if flags.no_replace {
                return Err(Errno::Exist.into());
            }
            let dst_dir = state.node(*dst)?.kind() == Kind::Dir;
            match (src_dir, dst_dir) {
                (true, false) => return Err(Errno::NotDir.into()),
                (false, true) => return Err(Errno::IsDir.into()),
                _ => {}
            }
            if dst_dir && !state.is_empty(*dst)? {
                return Err(Errno::NotEmpty.into());
            }
            state.remove(new_parent, dst_name, *dst, now, &self.overlay)?;
        }
        state.own(parent)?;
        state.own(new_parent)?;
        state.touch(parent, now)?;
        if new_parent != parent {
            state.touch(new_parent, now)?;
        }
        state.detach(parent, &src_name, src)?;
        state.attach(new_parent, new_name.clone(), src)?;
        state.node_mut(src)?.ctime = now;
        state.own(src)?;
        state.record(src)?;
        let to = state.path(src);
        if let Some(from) = from {
            state.log(JournalKind::Renamed { from }, to);
        }
        Ok(())
    }

    fn setattr_in(
        &self,
        state: &mut State<FileOf<E>>,
        ino: u64,
        set: SetAttr,
    ) -> Result<Attr, Stop> {
        state.ensure_live(ino)?;
        let kind = state.node(ino)?.kind();
        if let Some(size) = set.size {
            match kind {
                Kind::Dir => return Err(Errno::IsDir.into()),
                Kind::Symlink => return Err(Errno::Inval.into()),
                Kind::File => {}
            }
            Self::writable(state)?;
            self.copy_up(state, ino, size == 0)?;
        }
        let perm = set.perm.filter(|_| kind != Kind::Symlink);
        let changes = set.size.is_some() || perm.is_some() || set.mtime.is_some();
        if !changes {
            return state.attr(ino);
        }
        Self::writable(state)?;
        let now = self.now();
        let path = state.path(ino);
        if let Some(size) = set.size {
            self.cut(state, ino, size)?;
        }
        let node = state.node_mut(ino)?;
        if let Some(perm) = perm {
            node.perm = perm & 0o7777;
        }
        if let Some(time) = set.mtime {
            node.mtime = match time {
                TimeSet::Now => now,
                TimeSet::At(time) => time,
            };
        }
        node.ctime = now;
        state.own(ino)?;
        state.record(ino)?;
        state.log(JournalKind::Modified, path);
        state.attr(ino)
    }

    fn readdir_in(
        state: &mut State<FileOf<E>>,
        ino: u64,
        fh: u64,
        offset: u64,
        plus: bool,
        add: &mut (dyn FnMut(DirEntry<'_>) -> bool + Send),
    ) -> Result<(), Stop> {
        let handle = Self::handle(state, ino, fh)?;
        state.live(ino)?;
        let listing = match (&handle.listing, offset) {
            (Some(listing), 1..) => Arc::clone(listing),
            (Some(_), 0) => {
                let listing: Arc<[(Name, u64, Kind)]> = state.entries(ino)?.into();
                if let Some(handle) = state.handles.get_mut(&fh) {
                    handle.listing = Some(Arc::clone(&listing));
                }
                listing
            }
            (None, _) => return Err(Errno::BadF.into()),
        };
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, (name, number, kind)) in listing.iter().enumerate().skip(start) {
            // An entry gone, or another inode under its name since the listing: left out.
            if state.peek(ino, name.as_str()) != Some(*number) {
                continue;
            }
            let attr = if plus {
                state.child(ino, name.as_str())?;
                Some(state.attr(*number)?)
            } else {
                None
            };
            let entry = DirEntry {
                name: name.as_str(),
                ino: *number,
                kind: *kind,
                next: index as u64 + 1,
                attr,
            };
            if !add(entry) {
                break;
            }
            if plus && !state.uncounted {
                state.node_mut(*number)?.lookups += 1;
            }
        }
        Ok(())
    }

    fn create_in(
        &self,
        state: &mut State<FileOf<E>>,
        parent: u64,
        name: &Name,
        mode: u32,
        flags: OpenFlags,
    ) -> Result<(Entry, Opened), Stop> {
        Self::writable(state)?;
        state.ensure_live(parent)?;
        if let Some((ino, _)) = state.find(parent, name.as_str(), self.options.case_insensitive)? {
            if flags.exclusive {
                return Err(Errno::Exist.into());
            }
            match state.node(ino)?.kind() {
                Kind::Dir => return Err(Errno::IsDir.into()),
                Kind::Symlink => return Err(Errno::Exist.into()),
                Kind::File => {}
            }
            let opened = self.open_in(state, ino, flags)?;
            return Ok((Self::entry(state, ino)?, opened));
        }
        let ino = state.alloc(1);
        let file = self.overlay.create_file(ino).map_err(|e| io(&e))?;
        let body = Body::File(FileBody {
            content: Content::Overlay {
                file: Arc::new(file),
                size: 0,
                key: ino,
            },
            hash: Some(ContentId::of(b"")),
            generation: 0,
            dirty: false,
            backed: false,
            copied: None,
        });
        let perm = u16::try_from(mode & 0o7777).unwrap_or(0o644);
        let node = self.new_node(name.clone(), perm, body);
        let entry = self.make(state, parent, name.clone(), node, ino)?;
        let fh = state.next_fh;
        state.next_fh += 1;
        state.handles.insert(
            fh,
            Handle {
                ino,
                read: flags.read || !flags.write,
                write: flags.write,
                append: flags.append,
                listing: None,
            },
        );
        state.node_mut(ino)?.opens += 1;
        Ok((
            entry,
            Opened {
                fh,
                keep_cache: false,
                backing: None,
                size: entry.attr.size,
            },
        ))
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> RequestFs for Vfs<E, S, O> {
    async fn lookup(&self, parent: u64, name: &[u8]) -> Result<Entry, Errno> {
        let wanted = match name {
            b"." => Wanted::Itself,
            b".." => Wanted::Parent,
            _ => Wanted::Named(name_of(name)?),
        };
        let ci = self.options.case_insensitive;
        self.run(|state| {
            state.ensure_live(parent)?;
            state.dir(parent)?;
            let ino = match &wanted {
                Wanted::Itself => parent,
                Wanted::Parent if parent == ROOT => ROOT,
                Wanted::Parent => match state.node(parent)?.parent {
                    0 => return Err(Errno::NoEnt.into()),
                    up => up,
                },
                Wanted::Named(name) => {
                    state
                        .find(parent, name.as_str(), ci)?
                        .ok_or(Errno::NoEnt)?
                        .0
                }
            };
            Self::entry(state, ino)
        })
        .await
    }

    fn forget(&self, ino: u64, count: u64) {
        let mut state = self.lock();
        if state.uncounted {
            return;
        }
        if let Some(node) = state.nodes.get_mut(&ino) {
            node.lookups = node.lookups.saturating_sub(count);
            state.maybe_drop(ino, &self.overlay);
        }
        let _ = self.finish(&mut state);
    }

    async fn getattr(&self, ino: u64) -> Result<Attr, Errno> {
        self.run(|state| {
            state.ensure_live(ino)?;
            state.attr(ino)
        })
        .await
    }

    async fn setattr(&self, ino: u64, _fh: Option<u64>, set: SetAttr) -> Result<Attr, Errno> {
        self.run(|state| self.setattr_in(state, ino, set)).await
    }

    async fn readlink(&self, ino: u64) -> Result<Vec<u8>, Errno> {
        self.run(|state| {
            state.ensure_live(ino)?;
            let Body::Link(link) = &state.node(ino)?.body else {
                return Err(Errno::Inval.into());
            };
            if let Some(target) = &link.target {
                return Ok(target.to_vec());
            }
            let (id, _) = link.base.ok_or(Errno::Io)?;
            let file = self
                .cache
                .open_content(id)
                .map_err(|e| io(&e))?
                .ok_or(Stop::Content(id))?;
            let target = State::read_all(&file)?;
            if let Body::Link(link) = &mut state.node_mut(ino)?.body {
                link.target = Some(target.clone().into());
            }
            Ok(target)
        })
        .await
    }

    async fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Result<Entry, Errno> {
        let name = name_of(name)?;
        let target: Arc<[u8]> = target.into();
        self.run(|state| {
            Self::writable(state)?;
            self.free(state, parent, &name)?;
            let ino = state.alloc(1);
            let body = Body::Link(LinkBody {
                base: None,
                target: Some(Arc::clone(&target)),
            });
            let node = self.new_node(name.clone(), LINK_PERM, body);
            self.make(state, parent, name.clone(), node, ino)
        })
        .await
    }

    async fn mkdir(&self, parent: u64, name: &[u8], mode: u32) -> Result<Entry, Errno> {
        let name = name_of(name)?;
        self.run(|state| {
            Self::writable(state)?;
            self.free(state, parent, &name)?;
            let ino = state.alloc(1);
            let body = Body::Dir(DirBody {
                original: None,
                listing: Some(Arc::from(Vec::new())),
                deltas: Some(std::collections::BTreeMap::new()),
                fold: None,
                stamp: None,
                numbered: None,
                pending: None,
            });
            let perm = u16::try_from(mode & 0o7777).unwrap_or(0o755);
            let node = self.new_node(name.clone(), perm, body);
            self.make(state, parent, name.clone(), node, ino)
        })
        .await
    }

    async fn unlink(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        let name = name_of(name)?;
        let ci = self.options.case_insensitive;
        self.run(|state| {
            Self::writable(state)?;
            state.ensure_live(parent)?;
            let (ino, real) = state.find(parent, name.as_str(), ci)?.ok_or(Errno::NoEnt)?;
            if state.node(ino)?.kind() == Kind::Dir {
                return Err(Errno::IsDir.into());
            }
            state.remove(parent, &real, ino, self.now(), &self.overlay)
        })
        .await
    }

    async fn rmdir(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        let name = name_of(name)?;
        let ci = self.options.case_insensitive;
        self.run(|state| {
            Self::writable(state)?;
            state.ensure_live(parent)?;
            let (ino, real) = state.find(parent, name.as_str(), ci)?.ok_or(Errno::NoEnt)?;
            if state.node(ino)?.kind() != Kind::Dir {
                return Err(Errno::NotDir.into());
            }
            if !state.is_empty(ino)? {
                return Err(Errno::NotEmpty.into());
            }
            state.remove(parent, &real, ino, self.now(), &self.overlay)
        })
        .await
    }

    async fn rename(
        &self,
        parent: u64,
        name: &[u8],
        new_parent: u64,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        let name = name_of(name)?;
        let new_name = name_of(new_name)?;
        self.run(|state| self.rename_in(state, parent, &name, new_parent, &new_name, flags))
            .await
    }

    async fn open(&self, ino: u64, flags: OpenFlags) -> Result<Opened, Errno> {
        self.run(|state| {
            state.ensure_live(ino)?;
            self.open_in(state, ino, flags)
        })
        .await
    }

    async fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let (file, len) = self
            .run(|state| {
                let handle = Self::handle(state, ino, fh)?;
                if !handle.read {
                    return Err(Errno::BadF.into());
                }
                state.live(ino)?;
                let Body::File(body) = &mut state.node_mut(ino)?.body else {
                    return Err(Errno::BadF.into());
                };
                match &mut body.content {
                    // A move of the base gave an open file another content of the base.
                    Content::Base {
                        id,
                        file: slot @ None,
                        size,
                    } => {
                        let file = self
                            .cache
                            .open_content(*id)
                            .map_err(|e| io(&e))?
                            .ok_or(Stop::Content(*id))?;
                        let file = Arc::new(file);
                        *slot = Some(Arc::clone(&file));
                        Ok((file, *size))
                    }
                    Content::Base {
                        file: Some(file),
                        size,
                        ..
                    }
                    | Content::Overlay { file, size, .. } => Ok((Arc::clone(file), *size)),
                }
            })
            .await?;
        let end = len.min(offset.saturating_add(u64::from(size)));
        let want = usize::try_from(end.saturating_sub(offset)).map_err(|_| Errno::Inval)?;
        let mut buf = vec![0; want];
        let mut got = 0;
        while got < want {
            match file.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Errno::of_io(&error)),
            }
        }
        buf.truncate(got);
        Ok(buf)
    }

    async fn write(&self, ino: u64, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        let written = u32::try_from(data.len()).map_err(|_| Errno::Inval)?;
        self.run(|state| {
            Self::writable(state)?;
            let handle = Self::handle(state, ino, fh)?;
            if !handle.write {
                return Err(Errno::BadF.into());
            }
            state.live(ino)?;
            let append = handle.append;
            self.copy_up(state, ino, false)?;
            let now = self.now();
            let path = state.path(ino);
            let node = state.node_mut(ino)?;
            let Body::File(body) = &mut node.body else {
                return Err(Errno::BadF.into());
            };
            let Content::Overlay { file, size, .. } = &mut body.content else {
                return Err(Errno::Io.into());
            };
            let at = if append { *size } else { offset };
            let end = at.checked_add(data.len() as u64).ok_or(Errno::FBig)?;
            file.write_all_at(data, at).map_err(|e| io(&e))?;
            *size = (*size).max(end);
            body.hash = None;
            body.generation += 1;
            let lagged = std::mem::replace(&mut body.dirty, true);
            node.mtime = now;
            node.ctime = now;
            if !lagged {
                state.lagging.insert(ino);
            }
            state.log(JournalKind::Modified, path);
            Ok(written)
        })
        .await
    }

    async fn flush(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        self.run(|state| {
            Self::handle(state, ino, fh)?;
            Self::settle(state, ino)
        })
        .await
    }

    async fn release(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        self.run(|state| {
            Self::handle(state, ino, fh)?;
            state.handles.remove(&fh);
            Self::settle(state, ino)?;
            let node = state.node_mut(ino)?;
            node.opens = node.opens.saturating_sub(1);
            if node.opens == 0
                && let Body::File(FileBody {
                    content: Content::Base { file, .. },
                    ..
                }) = &mut node.body
            {
                // The last handle let go of the cache's file, and so does the core: evicted,
                // its space is free, and the next open fetches it again.
                *file = None;
            }
            state.maybe_drop(ino, &self.overlay);
            Ok(())
        })
        .await
    }

    async fn fsync(&self, ino: u64, fh: u64, _datasync: bool) -> Result<(), Errno> {
        let file = self
            .run(|state| {
                Self::handle(state, ino, fh)?;
                state.live(ino)?;
                Self::settle(state, ino)?;
                Ok(match &state.node(ino)?.body {
                    Body::File(FileBody {
                        content: Content::Overlay { file, .. },
                        ..
                    }) => Some(Arc::clone(file)),
                    _ => None,
                })
            })
            .await?;
        if let Some(file) = file {
            let synced = Arc::clone(&file);
            self.env
                .blocking(move || synced.sync_data())
                .await
                .map_err(|error| Errno::of_io(&error))?;
            self.run(|state| {
                state.settle_copy(ino, &file);
                Ok(())
            })
            .await?;
        }
        self.overlay
            .persist(Durability::Disk)
            .await
            .map_err(|error| Errno::of_io(&error))
    }

    async fn opendir(&self, ino: u64) -> Result<u64, Errno> {
        self.run(|state| {
            state.ensure_live(ino)?;
            let listing: Arc<[(Name, u64, Kind)]> = state.entries(ino)?.into();
            let fh = state.next_fh;
            state.next_fh += 1;
            state.handles.insert(
                fh,
                Handle {
                    ino,
                    read: true,
                    write: false,
                    append: false,
                    listing: Some(listing),
                },
            );
            state.node_mut(ino)?.opens += 1;
            Ok(fh)
        })
        .await
    }

    async fn readdir(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        plus: bool,
        add: &mut (dyn FnMut(DirEntry<'_>) -> bool + Send),
    ) -> Result<(), Errno> {
        self.run(|state| Self::readdir_in(state, ino, fh, offset, plus, add))
            .await
    }

    async fn releasedir(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        self.run(|state| {
            Self::handle(state, ino, fh)?;
            state.handles.remove(&fh);
            let node = state.node_mut(ino)?;
            node.opens = node.opens.saturating_sub(1);
            state.maybe_drop(ino, &self.overlay);
            Ok(())
        })
        .await
    }

    async fn fsyncdir(&self, ino: u64, fh: u64, _datasync: bool) -> Result<(), Errno> {
        self.run(|state| {
            Self::handle(state, ino, fh)?;
            state.live(ino)
        })
        .await?;
        self.overlay
            .persist(Durability::Disk)
            .await
            .map_err(|error| Errno::of_io(&error))
    }

    async fn create(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        flags: OpenFlags,
    ) -> Result<(Entry, Opened), Errno> {
        let name = name_of(name)?;
        self.run(|state| self.create_in(state, parent, &name, mode, flags))
            .await
    }

    async fn statfs(&self, ino: u64) -> Result<StatFs, Errno> {
        self.run(|state| {
            state.ensure_live(ino)?;
            Ok(StatFs {
                block_size: 4096,
                blocks: 1 << 30,
                blocks_free: 1 << 29,
                blocks_available: 1 << 29,
                files: 1 << 30,
                files_free: 1 << 29,
                name_max: 255,
            })
        })
        .await
    }
}
