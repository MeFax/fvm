//! Personal accounts: the person on the host gets an account of their own
//! in the VM, as on a server they were given.
//!
//! Images differ in which tools they ship (`useradd`, `adduser`, neither),
//! so the account files are edited directly: one line each in `/etc/passwd`,
//! `/etc/group` and `/etc/shadow`, membership in the administrators' groups,
//! a home directory from `/etc/skel`, and a password-free rule for sudo or
//! doas when the image has one of them.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Groups whose members administer the system, by distribution family.
const ADMIN_GROUPS: [&str; 2] = ["sudo", "wheel"];
/// The first id of accounts for people.
const FIRST_ID: u32 = 1000;
/// Beyond this, ids belong to `nobody` and to user namespaces.
const LAST_ID: u32 = 59_999;

/// What `ensure` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ensured {
    pub(crate) created: bool,
    /// "sudo", "doas" or "".
    pub(crate) elevation: &'static str,
}

/// Whether `name` is a portable account name.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 32
        && (first.is_ascii_lowercase() || first == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The account files with `name` added; `None` when it exists already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Added {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) passwd: String,
    pub(crate) group: String,
    pub(crate) shadow: Option<String>,
}

/// Adds `name` to the contents of the account files.
pub(crate) fn add(
    name: &str,
    shell: &str,
    passwd: &str,
    group: &str,
    shadow: Option<&str>,
    days_since_epoch: u64,
) -> Result<Option<Added>, String> {
    if passwd
        .lines()
        .any(|line| line.split(':').next() == Some(name))
    {
        return Ok(None);
    }
    let used_uids: Vec<u32> = ids(passwd, 2);
    let used_gids: Vec<u32> = ids(group, 2);
    let own_group = group
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.first() == Some(&name))
        .and_then(|fields| fields.get(2)?.parse::<u32>().ok());

    let free = |taken: &dyn Fn(u32) -> bool| (FIRST_ID..=LAST_ID).find(|id| !taken(*id));
    let uid = match own_group {
        // A group of that name already exists: keep its id if free for the
        // user too, as tools that create both do.
        Some(gid) if !used_uids.contains(&gid) => Some(gid),
        Some(_) => free(&|id| used_uids.contains(&id)),
        None => free(&|id| used_uids.contains(&id) || used_gids.contains(&id)),
    }
    .ok_or("no free user id")?;
    let gid = own_group.unwrap_or(uid);

    let mut passwd = with_trailing_newline(passwd);
    passwd.push_str(&format!(
        "{name}:x:{uid}:{gid}:{name}:/home/{name}:{shell}\n"
    ));

    let mut lines: Vec<String> = group.lines().map(str::to_owned).collect();
    for line in &mut lines {
        let fields: Vec<&str> = line.split(':').collect();
        if let [group_name, password, id, members] = fields[..]
            && ADMIN_GROUPS.contains(&group_name)
            && !members.split(',').any(|member| member == name)
        {
            let members = if members.is_empty() {
                name.to_owned()
            } else {
                format!("{members},{name}")
            };
            *line = format!("{group_name}:{password}:{id}:{members}");
        }
    }
    if own_group.is_none() {
        lines.push(format!("{name}:x:{gid}:"));
    }
    let group = lines.join("\n") + "\n";

    let shadow = shadow.map(|shadow| {
        let mut shadow = with_trailing_newline(shadow);
        // `!`: no password to log in with; sudo and doas rules need none.
        shadow.push_str(&format!("{name}:!:{days_since_epoch}:0:99999:7:::\n"));
        shadow
    });
    Ok(Some(Added {
        uid,
        gid,
        passwd,
        group,
        shadow,
    }))
}

fn ids(file: &str, field: usize) -> Vec<u32> {
    file.lines()
        .filter_map(|line| line.split(':').nth(field)?.parse().ok())
        .collect()
}

fn with_trailing_newline(text: &str) -> String {
    let mut text = text.to_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Makes sure `name` exists in this guest, under `root` (`/` outside tests).
pub(crate) fn ensure(root: &Path, name: &str) -> io::Result<Ensured> {
    if !valid_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{name}` is not a valid account name"),
        ));
    }
    let etc = root.join("etc");
    let passwd = fs::read_to_string(etc.join("passwd"))?;
    let group = fs::read_to_string(etc.join("group")).unwrap_or_default();
    let shadow = fs::read_to_string(etc.join("shadow")).ok();
    let shell = ["bin/bash", "usr/bin/bash", "bin/zsh"]
        .iter()
        .find(|shell| root.join(shell).is_file())
        .map_or_else(|| "/bin/sh".to_owned(), |shell| format!("/{shell}"));
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 86_400);

    let added =
        add(name, &shell, &passwd, &group, shadow.as_deref(), days).map_err(io::Error::other)?;
    let created = added.is_some();
    if let Some(added) = added {
        replace(&etc.join("passwd"), &added.passwd)?;
        replace(&etc.join("group"), &added.group)?;
        if let Some(shadow) = &added.shadow {
            replace(&etc.join("shadow"), shadow)?;
        }
        make_home(root, name, added.uid, added.gid)?;
    }
    Ok(Ensured {
        created,
        elevation: allow_root(root, name)?,
    })
}

/// Writes `contents` over `path` atomically, keeping its mode and owner.
fn replace(path: &Path, contents: &str) -> io::Result<()> {
    let meta = fs::metadata(path).ok();
    let staged = path.with_extension("fvm-new");
    fs::write(&staged, contents)?;
    if let Some(meta) = meta {
        fs::set_permissions(&staged, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        std::os::unix::fs::chown(&staged, Some(meta.uid()), Some(meta.gid()))?;
    }
    fs::rename(staged, path)
}

/// Creates `/home/NAME` from `/etc/skel`, owned by the account.
fn make_home(root: &Path, name: &str, uid: u32, gid: u32) -> io::Result<()> {
    let home = root.join("home").join(name);
    if home.exists() {
        return Ok(());
    }
    fs::create_dir_all(root.join("home"))?;
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o750))?;
    let skel = root.join("etc/skel");
    if skel.is_dir() {
        copy_tree(&skel, &home)?;
    }
    chown_tree(&home, uid, gid)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&target)?;
            fs::set_permissions(&target, entry.metadata()?.permissions())?;
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn chown_tree(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))?;
    if fs::symlink_metadata(path)?.is_dir() {
        for entry in fs::read_dir(path)? {
            chown_tree(&entry?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// Lets `name` become root without a password, through whichever of sudo
/// and doas the image has; returns which.
fn allow_root(root: &Path, name: &str) -> io::Result<&'static str> {
    let has = |program: &str| {
        ["usr/bin", "bin", "usr/sbin", "sbin"]
            .iter()
            .any(|dir| root.join(dir).join(program).is_file())
    };
    if has("sudo") {
        let dir = root.join("etc/sudoers.d");
        fs::create_dir_all(&dir)?;
        write_rule(
            &dir.join(format!("90-fvm-{name}")),
            &format!("{name} ALL=(ALL:ALL) NOPASSWD: ALL\n"),
            0o440,
        )?;
        return Ok("sudo");
    }
    if has("doas") {
        let rule = format!("permit nopass {name}\n");
        let dir = root.join("etc/doas.d");
        if dir.is_dir() {
            write_rule(&dir.join(format!("fvm-{name}.conf")), &rule, 0o400)?;
        } else {
            let conf = root.join("etc/doas.conf");
            let current = fs::read_to_string(&conf).unwrap_or_default();
            if !current.lines().any(|line| line == rule.trim_end()) {
                write_rule(&conf, &(with_trailing_newline(&current) + &rule), 0o400)?;
            }
        }
        return Ok("doas");
    }
    Ok("")
}

fn write_rule(path: &Path, contents: &str, mode: u32) -> io::Result<()> {
    let staged = PathBuf::from(format!("{}.fvm-new", path.display()));
    fs::write(&staged, contents)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
    fs::rename(staged, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
                          nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n\
                          ubuntu:x:1000:1000:Ubuntu:/home/ubuntu:/bin/bash\n";
    const GROUP: &str = "root:x:0:\nsudo:x:27:\nwheel:x:10:alice\nubuntu:x:1000:\n";

    #[test]
    fn names_follow_the_portable_rules() {
        assert!(valid_name("ibrahim"));
        assert!(valid_name("_svc-1"));
        assert!(!valid_name(""));
        assert!(!valid_name("1abc"));
        assert!(!valid_name("-abc"));
        assert!(!valid_name("Ibrahim"));
        assert!(!valid_name("a b"));
        assert!(!valid_name("../etc"));
        assert!(!valid_name(&"a".repeat(33)));
    }

    #[test]
    fn adds_an_account_with_the_next_free_id() {
        let added = add(
            "ibrahim",
            "/bin/bash",
            PASSWD,
            GROUP,
            Some("root:*:1::::::\n"),
            20_000,
        )
        .expect("valid")
        .expect("new");
        assert_eq!((added.uid, added.gid), (1001, 1001));
        assert!(
            added
                .passwd
                .ends_with("ibrahim:x:1001:1001:ibrahim:/home/ibrahim:/bin/bash\n")
        );
        assert!(
            added.group.contains("\nsudo:x:27:ibrahim\n"),
            "{}",
            added.group
        );
        assert!(
            added.group.contains("\nwheel:x:10:alice,ibrahim\n"),
            "{}",
            added.group
        );
        assert!(added.group.ends_with("ibrahim:x:1001:\n"));
        assert_eq!(
            added.shadow.as_deref(),
            Some("root:*:1::::::\nibrahim:!:20000:0:99999:7:::\n")
        );
    }

    #[test]
    fn an_existing_account_is_left_alone() {
        assert_eq!(
            add("ubuntu", "/bin/sh", PASSWD, GROUP, None, 0).expect("valid"),
            None
        );
    }

    #[test]
    fn reuses_a_group_of_the_same_name() {
        let group = format!("{GROUP}dev:x:1500:\n");
        let added = add("dev", "/bin/sh", PASSWD, &group, None, 0)
            .expect("valid")
            .expect("new");
        assert_eq!((added.uid, added.gid), (1500, 1500));
        assert_eq!(added.group.matches("dev:x:1500:").count(), 1);
        assert_eq!(added.shadow, None);
    }

    #[test]
    fn ids_taken_by_groups_are_skipped_for_new_pairs() {
        let group = format!("{GROUP}docker:x:1001:\n");
        let added = add("ibrahim", "/bin/sh", PASSWD, &group, None, 0)
            .expect("valid")
            .expect("new");
        assert_eq!((added.uid, added.gid), (1002, 1002));
    }

    #[test]
    fn ensure_creates_the_account_home_and_sudo_rule() {
        // Handing the home directory to the new account needs root.
        if !rustix::process::geteuid().is_root() {
            return;
        }
        let root = std::env::temp_dir().join(format!("fvm-people-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("etc/skel")).expect("skel");
        fs::create_dir_all(root.join("usr/bin")).expect("bin");
        fs::write(root.join("etc/passwd"), PASSWD).expect("passwd");
        fs::write(root.join("etc/group"), GROUP).expect("group");
        fs::write(root.join("etc/skel/.profile"), "# profile\n").expect("profile");
        fs::write(root.join("usr/bin/sudo"), "").expect("sudo");

        let first = ensure(&root, "ibrahim").expect("ensure");
        assert_eq!(
            first,
            Ensured {
                created: true,
                elevation: "sudo"
            }
        );
        assert!(root.join("home/ibrahim/.profile").is_file());
        let rule = fs::read_to_string(root.join("etc/sudoers.d/90-fvm-ibrahim")).expect("rule");
        assert_eq!(rule, "ibrahim ALL=(ALL:ALL) NOPASSWD: ALL\n");

        let again = ensure(&root, "ibrahim").expect("again");
        assert!(!again.created);
        let passwd = fs::read_to_string(root.join("etc/passwd")).expect("passwd");
        assert_eq!(passwd.matches("ibrahim:").count(), 1);
        assert!(ensure(&root, "../evil").is_err());
        let _ = fs::remove_dir_all(root);
    }
}
