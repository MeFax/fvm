//! The 9P2000.L requests the Linux client sends, answered from the host's
//! file system.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::Export;
use crate::wire::{HEADER, Qid, Reader, Writer, kind};

/// The protocol this server speaks.
const VERSION: &str = "9P2000.L";
/// Largest message accepted, before and after negotiation.
const MAX_MSIZE: u32 = 1 << 20;
/// `Rread` and `Rreaddir` carry `count[4]` after the header.
const IO_HEADER: u32 = HEADER as u32 + 4;
/// No fid: what `afid` is without authentication.
const NOFID: u32 = u32::MAX;

mod errno {
    pub(super) const EPERM: u32 = 1;
    pub(super) const ENOENT: u32 = 2;
    pub(super) const EIO: u32 = 5;
    pub(super) const EBADF: u32 = 9;
    pub(super) const EACCES: u32 = 13;
    pub(super) const EBUSY: u32 = 16;
    pub(super) const EEXIST: u32 = 17;
    pub(super) const ENOTDIR: u32 = 20;
    pub(super) const EISDIR: u32 = 21;
    pub(super) const EINVAL: u32 = 22;
    pub(super) const ENOSPC: u32 = 28;
    pub(super) const EROFS: u32 = 30;
    pub(super) const ENOSYS: u32 = 38;
    pub(super) const ENOTEMPTY: u32 = 39;
    pub(super) const ELOOP: u32 = 40;
    pub(super) const EOPNOTSUPP: u32 = 95;
}

/// Linux open flags the server looks at.
mod open_flags {
    pub(super) const ACCESS_MASK: u32 = 0o3;
    pub(super) const WRONLY: u32 = 0o1;
    pub(super) const RDWR: u32 = 0o2;
    pub(super) const CREAT: u32 = 0o100;
    pub(super) const EXCL: u32 = 0o200;
    pub(super) const TRUNC: u32 = 0o1000;
}

/// `Tsetattr.valid` bits.
mod setattr {
    pub(super) const SIZE: u32 = 0x8;
    pub(super) const ATIME: u32 = 0x10;
    pub(super) const MTIME: u32 = 0x20;
    pub(super) const ATIME_SET: u32 = 0x80;
    pub(super) const MTIME_SET: u32 = 0x100;
    /// Mode, owner and group: accepted and ignored, Windows has no such bits.
    pub(super) const IGNORED: u32 = 0x1 | 0x2 | 0x4 | 0x40;
}

/// `Tgetattr`: the basic fields plus the birth time.
const GETATTR_ALL: u64 = 0x0000_0000_0000_0FFF;
/// `Tunlinkat.flags`: remove a directory.
const AT_REMOVEDIR: u32 = 0x200;
/// `Rstatfs.type`: what Linux calls a v9fs file system.
const V9FS_MAGIC: u32 = 0x0102_1997;
/// `d_type` values in `Rreaddir`.
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

type Errno = u32;

/// One connection's state: negotiated size, fids and qid numbers.
#[derive(Debug)]
pub struct Session {
    exports: Vec<Export>,
    msize: u32,
    fids: HashMap<u32, Fid>,
    qids: HashMap<(usize, PathBuf), u64>,
    next_qid: u64,
}

/// A file or directory the client holds, by its path under an export.
#[derive(Debug)]
struct Fid {
    export: usize,
    /// Components under the export's root.
    rel: PathBuf,
    open: Option<Opened>,
}

#[derive(Debug)]
enum Opened {
    File(File),
    /// Listing taken when reading started at offset 0.
    Dir(Vec<Entry>),
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    qid: Qid,
    kind: u8,
}

impl Session {
    /// A session serving `exports`.
    pub fn new(exports: Vec<Export>) -> Self {
        Self {
            exports,
            msize: MAX_MSIZE,
            fids: HashMap::new(),
            qids: HashMap::new(),
            next_qid: 1,
        }
    }

    /// The largest message the client may send now.
    pub(crate) fn max_message(&self) -> usize {
        self.msize as usize
    }

    /// Answers one request with one reply.
    pub fn handle(&mut self, kind: u8, tag: u16, body: &[u8]) -> Vec<u8> {
        let mut reader = Reader::new(body);
        let reply = match self.dispatch(kind, tag, &mut reader) {
            Ok(Ok(reply)) => reply,
            Ok(Err(errno)) => error(tag, errno),
            // Malformed request.
            Err(_) => error(tag, errno::EINVAL),
        };
        reply.finish()
    }

    fn dispatch(
        &mut self,
        kind: u8,
        tag: u16,
        r: &mut Reader<'_>,
    ) -> io::Result<Result<Writer, Errno>> {
        let reply = Writer::new(kind.wrapping_add(1), tag);
        Ok(match kind {
            kind::TVERSION => {
                let msize = r.u32()?;
                let version = r.string()?;
                Ok(self.version(reply, msize, &version))
            }
            kind::TAUTH => Err(errno::EOPNOTSUPP),
            kind::TATTACH => {
                let (fid, afid) = (r.u32()?, r.u32()?);
                let (_uname, aname) = (r.string()?, r.string()?);
                self.attach(reply, fid, afid, &aname)
            }
            kind::TFLUSH => Ok(reply),
            kind::TWALK => {
                let (fid, newfid) = (r.u32()?, r.u32()?);
                let count = r.u16()?;
                let names = (0..count)
                    .map(|_| r.string())
                    .collect::<io::Result<Vec<_>>>()?;
                self.walk(reply, fid, newfid, &names)
            }
            kind::TGETATTR => {
                let fid = r.u32()?;
                let mask = r.u64()?;
                self.getattr(reply, fid, mask)
            }
            kind::TSETATTR => {
                let fid = r.u32()?;
                let valid = r.u32()?;
                let (_mode, _uid, _gid) = (r.u32()?, r.u32()?, r.u32()?);
                let size = r.u64()?;
                let atime = (r.u64()?, r.u64()?);
                let mtime = (r.u64()?, r.u64()?);
                self.setattr(reply, fid, valid, size, atime, mtime)
            }
            kind::TLOPEN => {
                let (fid, flags) = (r.u32()?, r.u32()?);
                self.lopen(reply, fid, flags)
            }
            kind::TLCREATE => {
                let fid = r.u32()?;
                let name = r.string()?;
                let flags = r.u32()?;
                self.lcreate(reply, fid, &name, flags)
            }
            kind::TREAD => {
                let fid = r.u32()?;
                let offset = r.u64()?;
                let count = r.u32()?;
                self.read(reply, fid, offset, count)
            }
            kind::TWRITE => {
                let fid = r.u32()?;
                let offset = r.u64()?;
                let count = r.u32()?;
                let data = r.bytes(count as usize)?;
                self.write(reply, fid, offset, data)
            }
            kind::TREADDIR => {
                let fid = r.u32()?;
                let offset = r.u64()?;
                let count = r.u32()?;
                self.readdir(reply, fid, offset, count)
            }
            kind::TCLUNK => {
                let fid = r.u32()?;
                self.fids.remove(&fid).map(|_| reply).ok_or(errno::EBADF)
            }
            kind::TREMOVE => {
                let fid = r.u32()?;
                self.remove(reply, fid)
            }
            kind::TMKDIR => {
                let fid = r.u32()?;
                let name = r.string()?;
                self.mkdir(reply, fid, &name)
            }
            kind::TUNLINKAT => {
                let fid = r.u32()?;
                let name = r.string()?;
                let flags = r.u32()?;
                self.unlinkat(reply, fid, &name, flags)
            }
            kind::TRENAMEAT => {
                let old_dir = r.u32()?;
                let old_name = r.string()?;
                let new_dir = r.u32()?;
                let new_name = r.string()?;
                self.renameat(reply, old_dir, &old_name, new_dir, &new_name)
            }
            kind::TRENAME => {
                let (fid, dir) = (r.u32()?, r.u32()?);
                let name = r.string()?;
                self.rename(reply, fid, dir, &name)
            }
            kind::TSTATFS => {
                let fid = r.u32()?;
                self.statfs(reply, fid)
            }
            kind::TFSYNC => {
                let fid = r.u32()?;
                self.fsync(reply, fid)
            }
            kind::TLOCK => Ok({
                let mut reply = reply;
                reply.u8(0);
                reply
            }),
            kind::TGETLOCK => {
                let (_fid, _kind) = (r.u32()?, r.u8()?);
                let (start, length) = (r.u64()?, r.u64()?);
                let proc_id = r.u32()?;
                let client = r.string()?;
                let mut reply = reply;
                // F_UNLCK: nothing holds a conflicting lock.
                reply
                    .u8(2)
                    .u64(start)
                    .u64(length)
                    .u32(proc_id)
                    .string(&client);
                Ok(reply)
            }
            kind::TREADLINK => {
                let fid = r.u32()?;
                self.readlink(reply, fid)
            }
            kind::TXATTRWALK | kind::TXATTRCREATE => Err(errno::EOPNOTSUPP),
            kind::TSYMLINK | kind::TMKNOD | kind::TLINK => Err(errno::EPERM),
            _ => Err(errno::ENOSYS),
        })
    }

    fn version(&mut self, mut reply: Writer, msize: u32, version: &str) -> Writer {
        self.msize = msize.clamp(4096, MAX_MSIZE);
        self.fids.clear();
        let answer = if version.starts_with(VERSION) {
            VERSION
        } else {
            "unknown"
        };
        reply.u32(self.msize).string(answer);
        reply
    }

    fn attach(
        &mut self,
        mut reply: Writer,
        fid: u32,
        afid: u32,
        aname: &str,
    ) -> Result<Writer, Errno> {
        if afid != NOFID {
            return Err(errno::EOPNOTSUPP);
        }
        let export = self
            .exports
            .iter()
            .position(|export| export.name == aname)
            .or_else(|| (aname.is_empty() && self.exports.len() == 1).then_some(0))
            .ok_or(errno::ENOENT)?;
        if self.fids.contains_key(&fid) {
            return Err(errno::EBADF);
        }
        let meta = fs::metadata(&self.exports[export].root).map_err(|err| to_errno(&err))?;
        if !meta.is_dir() {
            return Err(errno::ENOTDIR);
        }
        let qid = self.qid(export, Path::new(""), &meta, true);
        self.fids.insert(
            fid,
            Fid {
                export,
                rel: PathBuf::new(),
                open: None,
            },
        );
        reply.qid(qid);
        Ok(reply)
    }

    fn walk(
        &mut self,
        mut reply: Writer,
        fid: u32,
        newfid: u32,
        names: &[String],
    ) -> Result<Writer, Errno> {
        let (export, start) = {
            let fid = self.fids.get(&fid).ok_or(errno::EBADF)?;
            (fid.export, fid.rel.clone())
        };
        if newfid != fid && self.fids.contains_key(&newfid) {
            return Err(errno::EBADF);
        }
        let mut rel = start;
        let mut qids = Vec::with_capacity(names.len());
        for name in names {
            // Only a directory that is not a link can be walked from.
            let here = self
                .symlink_meta(export, &rel)
                .map_err(|err| to_errno(&err))?;
            if !here.is_dir() || (is_link(&here) && !rel.as_os_str().is_empty()) {
                if qids.is_empty() {
                    return Err(if is_link(&here) {
                        errno::ELOOP
                    } else {
                        errno::ENOTDIR
                    });
                }
                break;
            }
            let next = match name.as_str() {
                "." => rel.clone(),
                // Never above the export's root.
                ".." => rel.parent().map(Path::to_path_buf).unwrap_or_default(),
                name if valid_name(name) => rel.join(name),
                _ => {
                    if qids.is_empty() {
                        return Err(errno::ENOENT);
                    }
                    break;
                }
            };
            match self.symlink_meta(export, &next) {
                Ok(meta) => {
                    let root = next.as_os_str().is_empty();
                    qids.push(self.qid(export, &next, &meta, root));
                    rel = next;
                }
                Err(err) if qids.is_empty() => return Err(to_errno(&err)),
                Err(_) => break,
            }
        }
        if qids.len() == names.len() {
            self.fids.insert(
                newfid,
                Fid {
                    export,
                    rel,
                    open: None,
                },
            );
        }
        reply.u16(u16::try_from(qids.len()).unwrap_or(u16::MAX));
        for qid in qids {
            reply.qid(qid);
        }
        Ok(reply)
    }

    fn getattr(&mut self, mut reply: Writer, fid: u32, mask: u64) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        let meta = self
            .symlink_meta(export, &rel)
            .map_err(|err| to_errno(&err))?;
        let root = rel.as_os_str().is_empty();
        let qid = self.qid(export, &rel, &meta, root);
        let read_only = self.exports[export].read_only || meta.permissions().readonly();
        let mode = if qid.kind == Qid::DIR {
            0o040_000 | if read_only { 0o555 } else { 0o755 }
        } else if qid.kind == Qid::SYMLINK {
            0o120_777
        } else {
            0o100_000 | if read_only { 0o555 } else { 0o755 }
        };
        let size = meta.len();
        let (atime, mtime, btime) = (
            timestamp(meta.accessed()),
            timestamp(meta.modified()),
            timestamp(meta.created()),
        );
        reply
            .u64(mask & GETATTR_ALL)
            .qid(qid)
            .u32(mode)
            .u32(0)
            .u32(0)
            .u64(if meta.is_dir() { 2 } else { 1 })
            .u64(0)
            .u64(size)
            .u64(4096)
            .u64(size.div_ceil(512))
            .u64(atime.0)
            .u64(atime.1)
            .u64(mtime.0)
            .u64(mtime.1)
            // No inode change time on Windows: the modification time.
            .u64(mtime.0)
            .u64(mtime.1)
            .u64(btime.0)
            .u64(btime.1)
            .u64(0)
            .u64(0);
        Ok(reply)
    }

    fn setattr(
        &mut self,
        reply: Writer,
        fid: u32,
        valid: u32,
        size: u64,
        atime: (u64, u64),
        mtime: (u64, u64),
    ) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        let changes = valid & !setattr::IGNORED;
        if changes == 0 {
            return Ok(reply);
        }
        self.writable(export)?;
        let path = self.host_path(export, &rel);
        if fs::symlink_metadata(&path)
            .map_err(|err| to_errno(&err))?
            .is_dir()
        {
            // Directory sizes and times are the file system's business.
            return Ok(reply);
        }
        let file = open_options(false, true)
            .open(&path)
            .map_err(|err| to_errno(&err))?;
        if valid & setattr::SIZE != 0 {
            file.set_len(size).map_err(|err| to_errno(&err))?;
        }
        let time = |set: u32, given: (u64, u64)| {
            if valid & set != 0 {
                UNIX_EPOCH + std::time::Duration::new(given.0, u32::try_from(given.1).unwrap_or(0))
            } else {
                SystemTime::now()
            }
        };
        let mut times = fs::FileTimes::new();
        if valid & setattr::ATIME != 0 {
            times = times.set_accessed(time(setattr::ATIME_SET, atime));
        }
        if valid & setattr::MTIME != 0 {
            times = times.set_modified(time(setattr::MTIME_SET, mtime));
        }
        if valid & (setattr::ATIME | setattr::MTIME) != 0 {
            file.set_times(times).map_err(|err| to_errno(&err))?;
        }
        Ok(reply)
    }

    fn lopen(&mut self, mut reply: Writer, fid: u32, flags: u32) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        if self.fids.get(&fid).is_some_and(|fid| fid.open.is_some()) {
            return Err(errno::EBADF);
        }
        let meta = self
            .symlink_meta(export, &rel)
            .map_err(|err| to_errno(&err))?;
        let root = rel.as_os_str().is_empty();
        let qid = self.qid(export, &rel, &meta, root);
        let opened = if qid.kind == Qid::DIR {
            Opened::Dir(Vec::new())
        } else if qid.kind == Qid::SYMLINK {
            return Err(errno::ELOOP);
        } else {
            let access = flags & open_flags::ACCESS_MASK;
            let write = access == open_flags::WRONLY || access == open_flags::RDWR;
            let truncate = flags & open_flags::TRUNC != 0;
            if write || truncate {
                self.writable(export)?;
            }
            let file = open_options(access != open_flags::WRONLY, write || truncate)
                .truncate(truncate)
                .open(self.host_path(export, &rel))
                .map_err(|err| to_errno(&err))?;
            Opened::File(file)
        };
        if let Some(fid) = self.fids.get_mut(&fid) {
            fid.open = Some(opened);
        }
        reply.qid(qid).u32(self.msize - IO_HEADER);
        Ok(reply)
    }

    fn lcreate(
        &mut self,
        mut reply: Writer,
        fid: u32,
        name: &str,
        flags: u32,
    ) -> Result<Writer, Errno> {
        let (export, dir) = self.fid_path(fid)?;
        self.writable(export)?;
        if !valid_name(name) {
            return Err(errno::EINVAL);
        }
        let rel = dir.join(name);
        let access = flags & open_flags::ACCESS_MASK;
        let mut options = open_options(access != open_flags::WRONLY, true);
        if flags & open_flags::EXCL != 0 || flags & open_flags::CREAT == 0 {
            options.create_new(true);
        } else {
            options.create(true);
        }
        let file = options
            .truncate(flags & open_flags::TRUNC != 0 && flags & open_flags::EXCL == 0)
            .open(self.host_path(export, &rel))
            .map_err(|err| to_errno(&err))?;
        let meta = file.metadata().map_err(|err| to_errno(&err))?;
        let qid = self.qid(export, &rel, &meta, false);
        if let Some(fid) = self.fids.get_mut(&fid) {
            fid.rel = rel;
            fid.open = Some(Opened::File(file));
        }
        reply.qid(qid).u32(self.msize - IO_HEADER);
        Ok(reply)
    }

    fn read(
        &mut self,
        mut reply: Writer,
        fid: u32,
        offset: u64,
        count: u32,
    ) -> Result<Writer, Errno> {
        let limit = count.min(self.msize - IO_HEADER) as usize;
        let Some(Opened::File(file)) = self.fids.get(&fid).and_then(|fid| fid.open.as_ref()) else {
            return Err(errno::EBADF);
        };
        let mut data = vec![0u8; limit];
        let mut filled = 0;
        while filled < limit {
            match read_at(file, &mut data[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(to_errno(&err)),
            }
        }
        reply.u32(filled as u32).bytes(&data[..filled]);
        Ok(reply)
    }

    fn write(
        &mut self,
        mut reply: Writer,
        fid: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<Writer, Errno> {
        let export = self.fids.get(&fid).ok_or(errno::EBADF)?.export;
        self.writable(export)?;
        let Some(Opened::File(file)) = self.fids.get(&fid).and_then(|fid| fid.open.as_ref()) else {
            return Err(errno::EBADF);
        };
        let mut written = 0;
        while written < data.len() {
            match write_at(file, &data[written..], offset + written as u64) {
                Ok(0) => return Err(errno::ENOSPC),
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(to_errno(&err)),
            }
        }
        reply.u32(written as u32);
        Ok(reply)
    }

    fn readdir(
        &mut self,
        mut reply: Writer,
        fid: u32,
        offset: u64,
        count: u32,
    ) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        if !matches!(
            self.fids.get(&fid).and_then(|fid| fid.open.as_ref()),
            Some(Opened::Dir(_))
        ) {
            return Err(errno::EBADF);
        }
        if offset == 0 {
            let listing = self.list(export, &rel)?;
            if let Some(fid) = self.fids.get_mut(&fid) {
                fid.open = Some(Opened::Dir(listing));
            }
        }
        let Some(Opened::Dir(entries)) = self.fids.get(&fid).and_then(|fid| fid.open.as_ref())
        else {
            return Err(errno::EBADF);
        };
        let limit = count.min(self.msize - IO_HEADER) as usize;
        let mut body = Writer::new(0, 0);
        let mut used = 0;
        for (index, entry) in entries.iter().enumerate().skip(offset as usize) {
            let size = 13 + 8 + 1 + 2 + entry.name.len();
            if used + size > limit {
                break;
            }
            body.qid(entry.qid)
                .u64(index as u64 + 1)
                .u8(entry.kind)
                .string(&entry.name);
            used += size;
        }
        let body = body.finish();
        let data = &body[HEADER..];
        reply.u32(data.len() as u32).bytes(data);
        Ok(reply)
    }

    /// `.`, `..` and the directory's entries, with names a guest can use.
    fn list(&mut self, export: usize, rel: &Path) -> Result<Vec<Entry>, Errno> {
        let path = self.host_path(export, rel);
        let here = fs::symlink_metadata(&path).map_err(|err| to_errno(&err))?;
        let root = rel.as_os_str().is_empty();
        let mut entries = vec![Entry {
            name: ".".into(),
            qid: self.qid(export, rel, &here, root),
            kind: DT_DIR,
        }];
        let parent = rel.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Ok(meta) = self.symlink_meta(export, &parent) {
            entries.push(Entry {
                name: "..".into(),
                qid: self.qid(export, &parent, &meta, parent.as_os_str().is_empty()),
                kind: DT_DIR,
            });
        }
        for item in fs::read_dir(&path).map_err(|err| to_errno(&err))? {
            let Ok(item) = item else { continue };
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_name(&name) {
                continue;
            }
            let Ok(meta) = item.path().symlink_metadata() else {
                continue;
            };
            let qid = self.qid(export, &rel.join(&name), &meta, false);
            let kind = match qid.kind {
                Qid::DIR => DT_DIR,
                Qid::SYMLINK => DT_LNK,
                _ => DT_REG,
            };
            entries.push(Entry { name, qid, kind });
        }
        Ok(entries)
    }

    fn remove(&mut self, reply: Writer, fid: u32) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        self.fids.remove(&fid);
        self.writable(export)?;
        if rel.as_os_str().is_empty() {
            return Err(errno::EBUSY);
        }
        remove_path(&self.host_path(export, &rel))?;
        Ok(reply)
    }

    fn mkdir(&mut self, mut reply: Writer, fid: u32, name: &str) -> Result<Writer, Errno> {
        let (export, dir) = self.fid_path(fid)?;
        self.writable(export)?;
        if !valid_name(name) {
            return Err(errno::EINVAL);
        }
        let rel = dir.join(name);
        let path = self.host_path(export, &rel);
        fs::create_dir(&path).map_err(|err| to_errno(&err))?;
        let meta = fs::symlink_metadata(&path).map_err(|err| to_errno(&err))?;
        reply.qid(self.qid(export, &rel, &meta, false));
        Ok(reply)
    }

    fn unlinkat(
        &mut self,
        reply: Writer,
        fid: u32,
        name: &str,
        flags: u32,
    ) -> Result<Writer, Errno> {
        let (export, dir) = self.fid_path(fid)?;
        self.writable(export)?;
        if !valid_name(name) {
            return Err(errno::EINVAL);
        }
        let path = self.host_path(export, &dir.join(name));
        let meta = fs::symlink_metadata(&path).map_err(|err| to_errno(&err))?;
        let result = if flags & AT_REMOVEDIR != 0 {
            if !meta.is_dir() {
                return Err(errno::ENOTDIR);
            }
            fs::remove_dir(&path)
        } else {
            if meta.is_dir() && !is_link(&meta) {
                return Err(errno::EISDIR);
            }
            remove_link_or_file(&path, &meta)
        };
        result.map_err(|err| to_errno(&err))?;
        Ok(reply)
    }

    fn renameat(
        &mut self,
        reply: Writer,
        old_dir: u32,
        old_name: &str,
        new_dir: u32,
        new_name: &str,
    ) -> Result<Writer, Errno> {
        let (export, from_dir) = self.fid_path(old_dir)?;
        let (to_export, to_dir) = self.fid_path(new_dir)?;
        if export != to_export {
            return Err(errno::EINVAL);
        }
        if !valid_name(old_name) || !valid_name(new_name) {
            return Err(errno::EINVAL);
        }
        self.move_entry(export, &from_dir.join(old_name), &to_dir.join(new_name))?;
        Ok(reply)
    }

    fn rename(&mut self, reply: Writer, fid: u32, dir: u32, name: &str) -> Result<Writer, Errno> {
        let (export, from) = self.fid_path(fid)?;
        let (to_export, to_dir) = self.fid_path(dir)?;
        if export != to_export || from.as_os_str().is_empty() {
            return Err(errno::EINVAL);
        }
        if !valid_name(name) {
            return Err(errno::EINVAL);
        }
        self.move_entry(export, &from, &to_dir.join(name))?;
        Ok(reply)
    }

    /// Renames `from` to `to` and moves every fid and qid along.
    fn move_entry(&mut self, export: usize, from: &Path, to: &Path) -> Result<(), Errno> {
        self.writable(export)?;
        if to.starts_with(from) && to != from {
            return Err(errno::EINVAL);
        }
        fs::rename(self.host_path(export, from), self.host_path(export, to))
            .map_err(|err| to_errno(&err))?;
        for fid in self.fids.values_mut() {
            if fid.export == export && fid.rel.starts_with(from) {
                let rest = fid
                    .rel
                    .strip_prefix(from)
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                fid.rel = rebase(to, &rest);
            }
        }
        let moved: Vec<_> = self
            .qids
            .keys()
            .filter(|(owner, path)| *owner == export && path.starts_with(from))
            .cloned()
            .collect();
        for key in moved {
            if let Some(id) = self.qids.remove(&key) {
                let rest = key
                    .1
                    .strip_prefix(from)
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                self.qids.insert((export, rebase(to, &rest)), id);
            }
        }
        Ok(())
    }

    fn statfs(&mut self, mut reply: Writer, fid: u32) -> Result<Writer, Errno> {
        let (export, _) = self.fid_path(fid)?;
        let (total, free, available) = disk_space(&self.exports[export].root);
        let block = 4096;
        reply
            .u32(V9FS_MAGIC)
            .u32(block)
            .u64(total / u64::from(block))
            .u64(free / u64::from(block))
            .u64(available / u64::from(block))
            .u64(0)
            .u64(0)
            .u64(0)
            .u32(255);
        Ok(reply)
    }

    fn fsync(&mut self, reply: Writer, fid: u32) -> Result<Writer, Errno> {
        match self.fids.get(&fid).and_then(|fid| fid.open.as_ref()) {
            Some(Opened::File(file)) => file.sync_all().map_err(|err| to_errno(&err))?,
            Some(Opened::Dir(_)) => {}
            None => return Err(errno::EBADF),
        }
        Ok(reply)
    }

    fn readlink(&mut self, mut reply: Writer, fid: u32) -> Result<Writer, Errno> {
        let (export, rel) = self.fid_path(fid)?;
        let target = fs::read_link(self.host_path(export, &rel)).map_err(|err| to_errno(&err))?;
        // Windows links name Windows paths; only relative ones mean
        // something in the guest.
        let text = target.to_string_lossy().replace('\\', "/");
        reply.string(&text);
        Ok(reply)
    }

    fn fid_path(&self, fid: u32) -> Result<(usize, PathBuf), Errno> {
        self.fids
            .get(&fid)
            .map(|fid| (fid.export, fid.rel.clone()))
            .ok_or(errno::EBADF)
    }

    fn writable(&self, export: usize) -> Result<(), Errno> {
        if self.exports[export].read_only {
            Err(errno::EROFS)
        } else {
            Ok(())
        }
    }

    fn host_path(&self, export: usize, rel: &Path) -> PathBuf {
        self.exports[export].root.join(rel)
    }

    fn symlink_meta(&self, export: usize, rel: &Path) -> io::Result<Metadata> {
        let path = self.host_path(export, rel);
        if rel.as_os_str().is_empty() {
            // The root may itself be a link the user chose to share.
            fs::metadata(path)
        } else {
            fs::symlink_metadata(path)
        }
    }

    /// A stable qid for `rel`: numbers are handed out per path, for the
    /// life of the session.
    fn qid(&mut self, export: usize, rel: &Path, meta: &Metadata, root: bool) -> Qid {
        let key = (export, rel.to_path_buf());
        let path = *self.qids.entry(key).or_insert_with(|| {
            let id = self.next_qid;
            self.next_qid += 1;
            id
        });
        let kind = if !root && is_link(meta) {
            Qid::SYMLINK
        } else if meta.is_dir() {
            Qid::DIR
        } else {
            Qid::FILE
        };
        Qid {
            kind,
            version: 0,
            path,
        }
    }
}

/// `base` followed by `rest`; `join` would add a trailing separator for an
/// empty `rest`, which names a directory.
fn rebase(base: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rest)
    }
}

fn error(tag: u16, errno: Errno) -> Writer {
    let mut reply = Writer::new(kind::RLERROR, tag);
    reply.u32(errno);
    reply
}

/// Whether `name` is one plain file name that means the same to Windows and
/// to the guest.
fn valid_name(name: &str) -> bool {
    const DEVICES: [&str; 22] = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    if name.is_empty() || name.len() > 255 || name == "." || name == ".." {
        return false;
    }
    if name
        .chars()
        .any(|c| c < ' ' || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    if name.ends_with(['.', ' ']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_lowercase();
    !DEVICES.contains(&stem.as_str())
}

/// Symbolic links and junctions: reported, never followed.
fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn open_options(read: bool, write: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(read).write(write);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open a link itself rather than where it points.
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

fn remove_path(path: &Path) -> Result<(), Errno> {
    let meta = fs::symlink_metadata(path).map_err(|err| to_errno(&err))?;
    if meta.is_dir() && !is_link(&meta) {
        fs::remove_dir(path)
    } else {
        remove_link_or_file(path, &meta)
    }
    .map_err(|err| to_errno(&err))
}

/// Removes a file, or a link without touching what it points at.
fn remove_link_or_file(path: &Path, meta: &Metadata) -> io::Result<()> {
    if meta.is_dir() {
        // A directory link (junction or directory symlink).
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

/// Total, free and available bytes of the volume holding `path`.
#[cfg(windows)]
fn disk_space(path: &Path) -> (u64, u64, u64) {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: NUL-terminated path; the outputs are plain locals.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 {
        (0, 0, 0)
    } else {
        (total, free, available)
    }
}

#[cfg(not(windows))]
fn disk_space(_path: &Path) -> (u64, u64, u64) {
    (0, 0, 0)
}

fn timestamp(time: io::Result<SystemTime>) -> (u64, u64) {
    time.ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |since| {
            (since.as_secs(), u64::from(since.subsec_nanos()))
        })
}

fn to_errno(err: &io::Error) -> Errno {
    use io::ErrorKind;
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION: in use elsewhere.
        if code == 32 || code == 33 {
            return errno::EBUSY;
        }
        // ERROR_DIR_NOT_EMPTY.
        if code == 145 {
            return errno::ENOTEMPTY;
        }
    }
    match err.kind() {
        ErrorKind::NotFound => errno::ENOENT,
        ErrorKind::PermissionDenied => errno::EACCES,
        ErrorKind::AlreadyExists => errno::EEXIST,
        ErrorKind::DirectoryNotEmpty => errno::ENOTEMPTY,
        ErrorKind::NotADirectory => errno::ENOTDIR,
        ErrorKind::IsADirectory => errno::EISDIR,
        ErrorKind::InvalidInput | ErrorKind::InvalidFilename => errno::EINVAL,
        ErrorKind::ReadOnlyFilesystem => errno::EROFS,
        ErrorKind::StorageFull => errno::ENOSPC,
        ErrorKind::ResourceBusy => errno::EBUSY,
        _ => errno::EIO,
    }
}

#[cfg(test)]
mod tests;
