use super::*;

const RWALK: u8 = kind::TWALK + 1;
const RREAD: u8 = kind::TREAD + 1;

/// Drives a session the way the Linux client would.
struct Client {
    session: Session,
}

impl Client {
    fn new(root: &Path, read_only: bool) -> Self {
        let mut client = Self {
            session: Session::new(vec![Export {
                name: "fvm0".into(),
                root: root.to_path_buf(),
                read_only,
            }]),
        };
        let (kind, _) = client.call(kind::TVERSION, |w| {
            w.u32(65536).string("9P2000.L");
        });
        assert_eq!(kind, kind::TVERSION + 1);
        let (kind, _) = client.call(kind::TATTACH, |w| {
            w.u32(0).u32(NOFID).string("root").string("fvm0").u32(0);
        });
        assert_eq!(kind, kind::TATTACH + 1);
        client
    }

    /// Sends one request; returns the reply's type and body.
    fn call(&mut self, kind: u8, build: impl FnOnce(&mut Writer)) -> (u8, Vec<u8>) {
        let mut request = Writer::new(kind, 7);
        build(&mut request);
        let request = request.finish();
        let reply = self.session.handle(kind, 7, &request[HEADER..]);
        assert_eq!(u16::from_le_bytes([reply[5], reply[6]]), 7, "tag echoed");
        (reply[4], reply[HEADER..].to_vec())
    }

    /// The errno of an `Rlerror`, or `None` for a success.
    fn errno(reply: &(u8, Vec<u8>)) -> Option<u32> {
        (reply.0 == kind::RLERROR).then(|| Reader::new(&reply.1).u32().expect("errno"))
    }

    fn walk(&mut self, fid: u32, newfid: u32, names: &[&str]) -> (u8, Vec<u8>) {
        self.call(kind::TWALK, |w| {
            w.u32(fid).u32(newfid).u16(names.len() as u16);
            for name in names {
                w.string(name);
            }
        })
    }

    fn lopen(&mut self, fid: u32, flags: u32) -> (u8, Vec<u8>) {
        self.call(kind::TLOPEN, |w| {
            w.u32(fid).u32(flags);
        })
    }

    fn read(&mut self, fid: u32) -> Vec<u8> {
        let (kind, body) = self.call(kind::TREAD, |w| {
            w.u32(fid).u64(0).u32(4096);
        });
        assert_eq!(kind, RREAD);
        let mut reader = Reader::new(&body);
        let count = reader.u32().expect("count") as usize;
        reader.bytes(count).expect("data").to_vec()
    }

    fn names(&mut self, fid: u32) -> Vec<String> {
        assert!(Self::errno(&self.walk(0, fid, &[])).is_none());
        assert!(Self::errno(&self.lopen(fid, 0)).is_none());
        let (_, body) = self.call(kind::TREADDIR, |w| {
            w.u32(fid).u64(0).u32(8192);
        });
        let mut reader = Reader::new(&body);
        let count = reader.u32().expect("count") as usize;
        let mut entries = Reader::new(reader.bytes(count).expect("entries"));
        let mut names = Vec::new();
        while entries.u8().is_ok() {
            entries.u32().expect("version");
            entries.u64().expect("path");
            entries.u64().expect("offset");
            entries.u8().expect("type");
            names.push(entries.string().expect("name"));
        }
        self.call(kind::TCLUNK, |w| {
            w.u32(fid);
        });
        names
    }
}

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fvm-9p-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("sub")).expect("scratch");
    fs::write(dir.join("hello.txt"), b"hi from the host").expect("file");
    dir
}

#[test]
fn reads_what_the_host_has() {
    let dir = scratch("read");
    let mut client = Client::new(&dir, false);
    let walked = client.walk(0, 1, &["hello.txt"]);
    assert_eq!(walked.0, RWALK);
    assert!(Client::errno(&client.lopen(1, 0)).is_none());
    assert_eq!(client.read(1), b"hi from the host");
    let names = client.names(9);
    for name in [".", "..", "hello.txt", "sub"] {
        assert!(names.contains(&name.to_owned()), "{names:?}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn creates_writes_renames_and_removes() {
    let dir = scratch("write");
    let mut client = Client::new(&dir, false);
    client.walk(0, 1, &[]);
    let created = client.call(kind::TLCREATE, |w| {
        w.u32(1)
            .string("new.txt")
            .u32(open_flags::CREAT | open_flags::RDWR)
            .u32(0o644)
            .u32(0);
    });
    assert!(Client::errno(&created).is_none(), "{created:?}");
    let wrote = client.call(kind::TWRITE, |w| {
        w.u32(1).u64(0).u32(5).bytes(b"guest");
    });
    assert!(Client::errno(&wrote).is_none());
    assert_eq!(client.read(1), b"guest");
    assert_eq!(fs::read(dir.join("new.txt")).expect("on host"), b"guest");

    // The open fid follows its file through a rename.
    let renamed = client.call(kind::TRENAMEAT, |w| {
        w.u32(0).string("new.txt").u32(0).string("moved.txt");
    });
    assert!(Client::errno(&renamed).is_none(), "{renamed:?}");
    assert!(dir.join("moved.txt").is_file());
    let attr = client.call(kind::TGETATTR, |w| {
        w.u32(1).u64(GETATTR_ALL);
    });
    assert!(Client::errno(&attr).is_none(), "{attr:?}");

    let made = client.call(kind::TMKDIR, |w| {
        w.u32(0).string("dir").u32(0o755).u32(0);
    });
    assert!(Client::errno(&made).is_none());
    assert!(dir.join("dir").is_dir());
    let removed = client.call(kind::TUNLINKAT, |w| {
        w.u32(0).string("dir").u32(AT_REMOVEDIR);
    });
    assert!(Client::errno(&removed).is_none());
    client.call(kind::TCLUNK, |w| {
        w.u32(1);
    });
    let unlinked = client.call(kind::TUNLINKAT, |w| {
        w.u32(0).string("moved.txt").u32(0);
    });
    assert!(Client::errno(&unlinked).is_none(), "{unlinked:?}");
    assert!(!dir.join("moved.txt").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn read_only_shares_refuse_every_change() {
    let dir = scratch("ro");
    let mut client = Client::new(&dir, true);
    client.walk(0, 1, &[]);
    let create = client.call(kind::TLCREATE, |w| {
        w.u32(1)
            .string("x")
            .u32(open_flags::CREAT | open_flags::WRONLY)
            .u32(0)
            .u32(0);
    });
    assert_eq!(Client::errno(&create), Some(errno::EROFS));
    let mkdir = client.call(kind::TMKDIR, |w| {
        w.u32(0).string("d").u32(0o755).u32(0);
    });
    assert_eq!(Client::errno(&mkdir), Some(errno::EROFS));
    client.walk(0, 2, &["hello.txt"]);
    assert_eq!(
        Client::errno(&client.lopen(2, open_flags::RDWR)),
        Some(errno::EROFS)
    );
    assert_eq!(
        Client::errno(&client.lopen(2, open_flags::TRUNC)),
        Some(errno::EROFS)
    );
    let unlink = client.call(kind::TUNLINKAT, |w| {
        w.u32(0).string("hello.txt").u32(0);
    });
    assert_eq!(Client::errno(&unlink), Some(errno::EROFS));
    // Reading still works.
    assert!(Client::errno(&client.lopen(2, 0)).is_none());
    assert_eq!(client.read(2), b"hi from the host");
    assert!(dir.join("hello.txt").is_file());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn names_cannot_leave_the_share_or_mean_something_else() {
    let dir = scratch("names");
    let mut client = Client::new(&dir, false);
    // `..` at the root stays at the root.
    let up = client.walk(0, 1, &[".."]);
    assert_eq!(up.0, RWALK);
    client.walk(1, 2, &["hello.txt"]);
    assert!(Client::errno(&client.lopen(2, 0)).is_none());
    assert_eq!(client.read(2), b"hi from the host");
    for bad in ["a:stream", "NUL", "con.txt", "a\\b", "x/y", "trailing.", ""] {
        let walked = client.walk(0, 3, &[bad]);
        assert_eq!(Client::errno(&walked), Some(errno::ENOENT), "{bad}");
        let made = client.call(kind::TMKDIR, |w| {
            w.u32(0).string(bad).u32(0o755).u32(0);
        });
        assert_eq!(Client::errno(&made), Some(errno::EINVAL), "{bad}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unknown_shares_and_fids_are_errors() {
    let dir = scratch("fids");
    let mut client = Client::new(&dir, false);
    let attach = client.call(kind::TATTACH, |w| {
        w.u32(5).u32(NOFID).string("root").string("other").u32(0);
    });
    assert_eq!(Client::errno(&attach), Some(errno::ENOENT));
    let walk = client.walk(42, 43, &["hello.txt"]);
    assert_eq!(Client::errno(&walk), Some(errno::EBADF));
    let unknown = client.call(200, |_| {});
    assert_eq!(Client::errno(&unknown), Some(errno::ENOSYS));
    let _ = fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn links_are_never_followed() {
    let dir = scratch("links");
    let outside = dir.with_extension("outside");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("secret"), b"secret").expect("secret");
    std::os::unix::fs::symlink(&outside, dir.join("escape")).expect("link");
    let mut client = Client::new(&dir, false);
    let through = client.walk(0, 1, &["escape", "secret"]);
    // The link itself is walked to, never through.
    let mut reader = Reader::new(&through.1);
    assert_eq!(through.0, RWALK);
    assert_eq!(reader.u16().expect("count"), 1);
    client.walk(0, 2, &["escape"]);
    assert_eq!(Client::errno(&client.lopen(2, 0)), Some(errno::ELOOP));
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(outside);
}
