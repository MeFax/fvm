//! Who a command runs as, resolved from the guest's `/etc/passwd` and
//! `/etc/group`.

/// An account a process can run as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    pub(crate) name: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// Supplementary groups, the primary group first.
    pub(crate) groups: Vec<u32>,
    pub(crate) home: String,
    pub(crate) shell: String,
}

impl Account {
    /// Whether processes need to give up root to run as this account.
    pub(crate) fn is_root(&self) -> bool {
        self.uid == 0 && self.gid == 0
    }
}

/// Resolves `spec` (`""`, `NAME`, `UID`, `NAME:GROUP`, `UID:GID`) against
/// the contents of `/etc/passwd` and `/etc/group`. An empty spec is root.
/// A numeric user without an entry runs with group id equal to its uid,
/// home `/` and `/bin/sh`.
pub(crate) fn resolve(spec: &str, passwd: &str, group: &str) -> Result<Account, String> {
    let (user, group_spec) = match spec.split_once(':') {
        Some((user, group)) => (user, Some(group)),
        None => (spec, None),
    };
    let users = parse_passwd(passwd);
    let mut account = if user.is_empty() {
        users
            .iter()
            .find(|entry| entry.uid == 0)
            .cloned()
            .unwrap_or_else(root)
    } else if let Ok(uid) = user.parse::<u32>() {
        users
            .iter()
            .find(|entry| entry.uid == uid)
            .cloned()
            .unwrap_or_else(|| Account {
                name: uid.to_string(),
                uid,
                gid: uid,
                groups: Vec::new(),
                home: "/".to_owned(),
                shell: "/bin/sh".to_owned(),
            })
    } else {
        users
            .iter()
            .find(|entry| entry.name == user)
            .cloned()
            .ok_or_else(|| format!("no user `{user}` in the VM's /etc/passwd"))?
    };

    let groups = parse_group(group);
    if let Some(group_spec) = group_spec.filter(|spec| !spec.is_empty()) {
        account.gid = match group_spec.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => groups
                .iter()
                .find(|(name, _, _)| name == group_spec)
                .map(|(_, gid, _)| *gid)
                .ok_or_else(|| format!("no group `{group_spec}` in the VM's /etc/group"))?,
        };
    }
    account.groups = std::iter::once(account.gid)
        .chain(
            groups
                .iter()
                .filter(|(_, _, members)| members.iter().any(|member| member == &account.name))
                .map(|(_, gid, _)| *gid),
        )
        .fold(Vec::new(), |mut list, gid| {
            if !list.contains(&gid) {
                list.push(gid);
            }
            list
        });
    Ok(account)
}

fn root() -> Account {
    Account {
        name: "root".to_owned(),
        uid: 0,
        gid: 0,
        groups: Vec::new(),
        home: "/root".to_owned(),
        shell: "/bin/sh".to_owned(),
    }
}

/// `name:password:uid:gid:gecos:home:shell` lines.
fn parse_passwd(passwd: &str) -> Vec<Account> {
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _, uid, gid, _, home, shell] = fields[..] else {
                return None;
            };
            Some(Account {
                name: name.to_owned(),
                uid: uid.parse().ok()?,
                gid: gid.parse().ok()?,
                groups: Vec::new(),
                home: home.to_owned(),
                shell: shell.to_owned(),
            })
        })
        .collect()
}

/// `name:password:gid:member,member` lines.
fn parse_group(group: &str) -> Vec<(String, u32, Vec<String>)> {
    group
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _, gid, members] = fields[..] else {
                return None;
            };
            let members = members
                .split(',')
                .filter(|member| !member.is_empty())
                .map(str::to_owned)
                .collect();
            Some((name.to_owned(), gid.parse().ok()?, members))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
                          daemon:x:1:1::/usr/sbin:/usr/sbin/nologin\n\
                          alice:x:1000:1000:Alice:/home/alice:/bin/zsh\n";
    const GROUP: &str = "root:x:0:\n\
                         wheel:x:10:alice,bob\n\
                         alice:x:1000:\n\
                         docker:x:999:alice\n";

    #[test]
    fn empty_means_root() {
        let account = resolve("", PASSWD, GROUP).expect("root");
        assert!(account.is_root());
        assert_eq!(account.shell, "/bin/bash");
    }

    #[test]
    fn names_resolve_with_their_groups() {
        let account = resolve("alice", PASSWD, GROUP).expect("alice");
        assert_eq!((account.uid, account.gid), (1000, 1000));
        assert_eq!(account.groups, vec![1000, 10, 999]);
        assert_eq!(account.home, "/home/alice");
        assert_eq!(account.shell, "/bin/zsh");
    }

    #[test]
    fn explicit_groups_override_the_primary_one() {
        assert_eq!(resolve("alice:wheel", PASSWD, GROUP).expect("ok").gid, 10);
        assert_eq!(resolve("alice:4242", PASSWD, GROUP).expect("ok").gid, 4242);
        assert!(resolve("alice:nope", PASSWD, GROUP).is_err());
    }

    #[test]
    fn numeric_users_need_no_entry() {
        let known = resolve("1000", PASSWD, GROUP).expect("ok");
        assert_eq!(known.name, "alice");
        let unknown = resolve("2000", PASSWD, GROUP).expect("ok");
        assert_eq!(
            (unknown.uid, unknown.gid, unknown.home.as_str()),
            (2000, 2000, "/")
        );
        assert!(!unknown.is_root());
    }

    #[test]
    fn unknown_names_are_errors() {
        let err = resolve("mallory", PASSWD, GROUP).expect_err("unknown");
        assert!(err.contains("mallory"));
    }
}
